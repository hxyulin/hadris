use core::fmt;

use hadris_io::Error;

/// A failed stream-device construction, retaining the stream for recovery.
///
/// The stream may have changed position before the seek failed. Recover it
/// with [`into_stream`](Self::into_stream), or inspect both values with
/// [`into_parts`](Self::into_parts).
/// `Display` includes the seek failure's context. The underlying device error
/// is available in the [source chain](core::error::Error::source).
///
/// Converting into [`Error`] or, with `std`, `std::io::Error` drops the
/// stream and preserves the failure's context and device error.
/// When discarding the stream and reporting the full error chain, use
/// `.map_err(StreamDeviceError::into_error)` to show the seek context once.
pub struct StreamDeviceError<T, E> {
    error: Error<E>,
    stream: T,
}

impl<T, E> StreamDeviceError<T, E> {
    #[cfg(any(feature = "sync", feature = "async"))]
    pub(crate) fn new(error: Error<E>, stream: T) -> Self {
        Self { error, stream }
    }

    /// Borrows the failure, including its device error and context.
    pub const fn error(&self) -> &Error<E> {
        &self.error
    }

    /// Borrows the stream that could not be measured.
    pub const fn stream(&self) -> &T {
        &self.stream
    }

    /// Returns the stream, dropping the error.
    pub fn into_stream(self) -> T {
        self.stream
    }

    /// Returns the error, dropping the stream.
    pub fn into_error(self) -> Error<E> {
        self.error
    }

    /// Returns the failure and the stream, in that order.
    pub fn into_parts(self) -> (Error<E>, T) {
        (self.error, self.stream)
    }
}

impl<T, E: fmt::Debug> fmt::Debug for StreamDeviceError<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamDeviceError")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl<T, E> fmt::Display for StreamDeviceError<T, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stream-device construction failed: {}", self.error)
    }
}

impl<T, E: core::error::Error + 'static> core::error::Error for StreamDeviceError<T, E> {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl<T, E> From<StreamDeviceError<T, E>> for Error<E> {
    fn from(error: StreamDeviceError<T, E>) -> Self {
        error.into_error()
    }
}

#[cfg(feature = "std")]
impl<T, E: core::error::Error + Send + Sync + 'static> From<StreamDeviceError<T, E>>
    for std::io::Error
{
    fn from(error: StreamDeviceError<T, E>) -> Self {
        error.into_error().into()
    }
}

#[cfg(all(test, feature = "std", any(feature = "sync", feature = "async")))]
mod tests {
    use super::*;
    use core::error::Error as _;

    #[test]
    fn reporting_the_inner_error_keeps_one_seek_context_and_the_device_cause() {
        let cause = std::io::Error::other("injected seek failure");
        let failure = StreamDeviceError::new(Error::device(cause, "measuring the stream"), ());
        let error = failure.into_error();
        let source = error.source().unwrap();
        assert_eq!(
            source.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Other
        );
        assert!(source.source().is_none());
    }
}
