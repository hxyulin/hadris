//! Integration tests for hadris-common types.

use hadris_common::types::endian::LittleEndian;
use hadris_common::types::number::{U16, U32};

#[test]
fn set_and_get() {
    let mut le = U32::<LittleEndian>::new(0);
    le.set(42);
    assert_eq!(le.get(), 42);
    le.set(u32::MAX);
    assert_eq!(le.get(), u32::MAX);
}

#[test]
fn number_display() {
    let v = U16::<LittleEndian>::new(1234);
    assert_eq!(format!("{v}"), "1234");
    assert_eq!(format!("{v:x}"), "0x04d2");
    assert_eq!(format!("{v:?}"), "U16(1234)");

    let v = U32::<LittleEndian>::new(0xDEAD);
    assert_eq!(format!("{v:X}"), "0x0000DEAD");
}
