#![cfg(feature = "sync")]

use hadris_io::sync::{Read, Seek};
use hadris_io::{Cursor, SeekFrom};

#[test]
fn cursor_seek_and_read_interleaved() {
    let data = b"ABCDEFGHIJ";
    let mut cursor = Cursor::new(data.as_slice());

    let mut buf = [0u8; 3];
    cursor.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ABC");

    cursor.seek(SeekFrom::Start(0)).unwrap();
    cursor.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ABC");

    cursor.seek(SeekFrom::End(-3)).unwrap();
    cursor.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"HIJ");

    cursor.seek(SeekFrom::Current(-5)).unwrap();
    cursor.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"FGH");
}

#[test]
fn pointers_forward_read_exact_overrides_on_trait_objects() {
    use core::convert::Infallible;
    use hadris_io::{ErrorType, ExactError};

    struct ExactReader;
    impl ErrorType for ExactReader {
        type Error = Infallible;
    }
    impl Read for ExactReader {
        fn read(&mut self, _: &mut [u8]) -> Result<usize, Self::Error> {
            Ok(0)
        }
        fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), ExactError<Self::Error>> {
            buf.fill(42);
            Ok(())
        }
    }

    fn check(mut reader: impl Read<Error = Infallible>) {
        let mut buf = [0; 4];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [42; 4]);
    }

    let borrowed: &mut dyn Read<Error = Infallible> = &mut ExactReader;
    check(borrowed);
    #[cfg(feature = "alloc")]
    {
        let boxed: Box<dyn Read<Error = Infallible>> = Box::new(ExactReader);
        check(boxed);
    }
}
