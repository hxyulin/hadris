use core::ops::Range;
use hadris_fs::{CheckReport, ErrorKind, Finding, Location};
use hadris_storage::BlockSize;

use crate::io::BlockBuf;

pub(crate) const PATH_LEN: usize = 1024;
const MIN_BITMAP: usize = 512;

pub(crate) type CheckBlock = BlockBuf<[u8; 4096]>;

/// Writes a UTF-16 path component with its leading slash.
pub(crate) fn utf16_component(out: &mut [u8], units: &[u16]) -> Option<usize> {
    *out.first_mut()? = b'/';
    let mut len = 1;
    for ch in char::decode_utf16(units.iter().copied()) {
        let mut utf8 = [0u8; 4];
        let bytes = ch
            .unwrap_or(char::REPLACEMENT_CHARACTER)
            .encode_utf8(&mut utf8)
            .as_bytes();
        out.get_mut(len..len + bytes.len())?.copy_from_slice(bytes);
        len += bytes.len();
    }
    Some(len)
}

pub(crate) fn check_block(
    scratch: &[u8],
    block_size: impl FnOnce() -> BlockSize,
) -> Result<CheckBlock, ErrorKind> {
    if scratch.len() < PATH_LEN + MIN_BITMAP {
        return Err(ErrorKind::LimitExceeded);
    }
    BlockBuf::new(block_size().get() as usize).ok_or(ErrorKind::Unsupported)
}

pub(crate) struct ClaimWindow<'a> {
    bits: &'a mut [u8],
    width: u32,
    end: u32,
    pub(crate) clusters: Range<u32>,
    pub(crate) passes: u32,
}

impl<'a> ClaimWindow<'a> {
    pub(crate) fn new(bits: &'a mut [u8], first: u32, last: u32, max_width: u32) -> Self {
        let width = (bits.len() as u64 * 8).min(u64::from(max_width)) as u32;
        Self {
            bits,
            width,
            end: last + 1,
            clusters: first..first,
            passes: 0,
        }
    }

    pub(crate) fn advance(&mut self) -> bool {
        let start = self.clusters.end;
        if self.passes > 0 && start >= self.end {
            return false;
        }
        self.clusters = start..start.saturating_add(self.width).min(self.end);
        self.bits.fill(0);
        self.passes += 1;
        true
    }

    pub(crate) fn claim(&mut self, cluster: u32) -> bool {
        if !self.clusters.contains(&cluster) {
            return false;
        }
        let (index, mask) = self.bit(cluster);
        let byte = &mut self.bits[index];
        let already_claimed = *byte & mask != 0;
        *byte |= mask;
        already_claimed
    }

    pub(crate) fn is_claimed(&self, cluster: u32) -> bool {
        let (index, mask) = self.bit(cluster);
        self.bits[index] & mask != 0
    }

    fn bit(&self, cluster: u32) -> (usize, u8) {
        let bit = (cluster - self.clusters.start) as usize;
        (bit / 8, 1 << (bit % 8))
    }
}

pub(crate) enum Scope {
    Volume,
    Dir,
    Entry,
}

pub(crate) struct Findings<'a, F> {
    path: &'a mut [u8],
    dir_len: usize,
    name_len: usize,
    hidden: u32,
    count: u64,
    first_pass: bool,
    sink: F,
}

impl<'a, F: FnMut(&Finding<'_>)> Findings<'a, F> {
    pub(crate) fn new(path: &'a mut [u8], sink: F) -> Self {
        Self {
            path,
            dir_len: 0,
            name_len: 0,
            hidden: 0,
            count: 0,
            first_pass: true,
            sink,
        }
    }

    pub(crate) fn total(&self, passes: u32) -> CheckReport {
        CheckReport::new(self.count, passes)
    }

    pub(crate) fn first_pass(&self) -> bool {
        self.first_pass
    }

    pub(crate) fn finish_pass(&mut self) {
        self.first_pass = false;
    }

    pub(crate) fn emit(&mut self, finding: Finding<'static>, scope: Scope) {
        self.count += 1;
        let len = match scope {
            Scope::Volume => None,
            Scope::Dir => Some(self.dir_len),
            Scope::Entry => Some(self.dir_len + self.name_len),
        };
        let finding = match len {
            None => finding,
            Some(0) => finding.with_path(b"/"),
            Some(len) => finding.with_path(&self.path[..len]),
        };
        (self.sink)(&finding);
    }

    pub(crate) fn once(&mut self, finding: Finding<'static>, scope: Scope) {
        if self.first_pass {
            self.emit(finding, scope);
        }
    }

    /// Call for each successive cluster, passing `None` to end the run.
    pub(crate) fn cluster_run(
        &mut self,
        first: &mut Option<u32>,
        cluster: Option<u32>,
        finding: Finding<'static>,
    ) {
        if let Some(cluster) = cluster {
            first.get_or_insert(cluster);
        } else if let Some(start) = first.take() {
            self.emit(
                finding.with_location(Location::Cluster(u64::from(start))),
                Scope::Volume,
            );
        }
    }

    pub(crate) fn reset_path(&mut self) {
        (self.dir_len, self.name_len, self.hidden) = (0, 0, 0);
    }

    pub(crate) fn clear_name(&mut self) {
        self.name_len = 0;
    }

    pub(crate) fn stage_name(&mut self, write: impl FnOnce(&mut [u8]) -> Option<usize>) {
        self.name_len = if self.hidden == 0 {
            write(&mut self.path[self.dir_len..]).unwrap_or(0)
        } else {
            0
        };
    }

    pub(crate) fn descend(&mut self) {
        if self.hidden > 0 || self.name_len == 0 {
            self.hidden += 1;
        } else {
            self.dir_len += self.name_len;
        }
        self.clear_name();
    }

    pub(crate) fn ascend(&mut self) {
        if self.hidden > 0 {
            self.hidden -= 1;
        } else {
            self.dir_len = self.path[..self.dir_len]
                .iter()
                .rposition(|&b| b == b'/')
                .unwrap_or(0);
        }
        self.clear_name();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_components_replace_unpaired_surrogates_and_require_a_whole_name() {
        let units = [u16::from(b'a'), 0xD83D, 0xDE00, 0xD800, u16::from(b'z')];
        let name = "/a\u{1f600}\u{fffd}z".as_bytes();
        let mut out = [0; 32];
        for len in 0..name.len() {
            assert_eq!(utf16_component(&mut out[..len], &units), None);
        }
        assert_eq!(
            utf16_component(&mut out[..name.len()], &units),
            Some(name.len())
        );
        assert_eq!(&out[..name.len()], name);
    }

    #[test]
    fn paths_recover_when_leaving_a_subtree_that_does_not_fit() {
        let mut path = [0; 4];
        let mut expected = [b"/a".as_slice(), b"/a/b", b"/"].into_iter();
        let mut findings = Findings::new(&mut path, |finding: &Finding<'_>| {
            assert_eq!(finding.path(), expected.next());
        });
        let finding = Finding::new("test", crate::Detail::BadName.code());
        findings.stage_name(|out| {
            out[..2].copy_from_slice(b"/a");
            Some(2)
        });
        findings.descend();
        findings.stage_name(|_| None);
        findings.descend();
        findings.stage_name(|_| panic!("hidden descendants do not use the path buffer"));
        findings.emit(finding, Scope::Entry);
        findings.ascend();
        findings.stage_name(|out| {
            out.copy_from_slice(b"/b");
            Some(2)
        });
        findings.emit(finding, Scope::Entry);
        findings.ascend();
        findings.emit(finding, Scope::Dir);
        assert_eq!(findings.total(1).findings(), 3);
    }
}
