use base64::{Engine, engine::general_purpose::STANDARD};

pub fn wrap(
    payload: &[u8],
    sectors: u64,
    runs: &[(u32, u64, u64, u64, u64)],
    edit: impl FnOnce(&mut [u8]),
) -> Vec<u8> {
    let mut file = vec![0xa5; 17];
    file.extend_from_slice(payload);
    let mut map = Vec::from(*b"mish");
    map.extend(1u32.to_be_bytes());
    map.extend(0u64.to_be_bytes());
    map.extend(sectors.to_be_bytes());
    map.extend(10u64.to_be_bytes());
    map.resize(200, 0);
    map.extend((runs.len() as u32).to_be_bytes());
    for &(kind, start, count, pos, len) in runs {
        map.extend(kind.to_be_bytes());
        map.extend(0u32.to_be_bytes());
        for n in [start, count, pos, len] {
            map.extend(n.to_be_bytes());
        }
    }
    edit(&mut map);
    let data = STANDARD.encode(map);
    let xml = format!(
        r#"<plist version="1.0"><dict><key>resource-fork</key><dict>
        <key>blkx</key><array><dict><key>Data</key><data>
        {data}
        </data></dict></array></dict></dict></plist>"#
    );
    let mut trailer = [0; 512];
    trailer[..4].copy_from_slice(b"koly");
    for (i, n) in [(4, 4u32), (8, 512), (56, 1), (60, 1)] {
        trailer[i..i + 4].copy_from_slice(&n.to_be_bytes());
    }
    for (i, n) in [
        (24, 7u64),
        (32, file.len() as u64 - 7),
        (216, file.len() as u64),
        (224, xml.len() as u64),
        (492, sectors),
    ] {
        trailer[i..i + 8].copy_from_slice(&n.to_be_bytes());
    }
    file.extend(xml.bytes());
    file.extend(trailer);
    file
}
