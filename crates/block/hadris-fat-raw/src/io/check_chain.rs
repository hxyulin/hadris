use hadris_fs::{ErrorKind, FsResult};

use crate::ChainGuard;

#[derive(Clone, Copy)]
pub(crate) enum End {
    Eoc,
    Bad(u32),
    Broken(u32),
    Cycle(u32),
}

pub(crate) struct Chain {
    pub len: u32,
    pub end: End,
}

pub(crate) enum Link {
    Next(u32),
    End(End),
}

io_transform! {

pub(crate) trait ChainSource {
    type DeviceError;

    async fn link(&mut self, cluster: u32) -> FsResult<Link, Self::DeviceError>;

    async fn step(&mut self, cluster: u32) -> FsResult<u32, Self::DeviceError> {
        match self.link(cluster).await? {
            Link::Next(next) => Ok(next),
            Link::End(_) => Err(ErrorKind::Corrupt.into()),
        }
    }

    /// Counts distinct clusters and locates the link that closes a cycle.
    async fn analyze(&mut self, first: u32) -> FsResult<Chain, Self::DeviceError> {
        let mut guard = ChainGuard::new(first);
        let mut cluster = first;
        let mut len = 1;
        let cycle_len = loop {
            cluster = match self.link(cluster).await? {
                Link::Next(next) => next,
                Link::End(end) => return Ok(Chain { len, end }),
            };
            if let Some(cycle_len) = guard.cycle_len(cluster) {
                break cycle_len;
            }
            len += 1;
        };

        let (mut slow, mut fast, mut last) = (first, first, first);
        for _ in 0..cycle_len {
            last = fast;
            fast = self.step(fast).await?;
        }
        let mut tail_len = 0;
        while slow != fast {
            slow = self.step(slow).await?;
            last = fast;
            fast = self.step(fast).await?;
            tail_len += 1;
        }
        Ok(Chain { len: tail_len + cycle_len, end: End::Cycle(last) })
    }
}

}
