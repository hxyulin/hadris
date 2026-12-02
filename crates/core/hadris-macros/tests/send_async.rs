use hadris_macros::send_async;

send_async! {
    mod nested {
        pub trait Dispatch {
            async fn dispatch<F: Fn() -> u8 + Send>(&self, callback: F) -> u32 {
                callback().into()
            }
        }

        pub struct Worker;
        impl Dispatch for Worker {}
    }
}

#[test]
fn generic_function_bounds_preserve_send_and_output() {
    use core::task::{Context, Poll, Waker};
    use nested::{Dispatch, Worker};

    fn dispatch(worker: &impl Dispatch) -> impl Future<Output = u32> + Send {
        worker.dispatch(|| 42)
    }

    let mut future = core::pin::pin!(dispatch(&Worker));
    let mut context = Context::from_waker(Waker::noop());
    assert_eq!(future.as_mut().poll(&mut context), Poll::Ready(42));
}
