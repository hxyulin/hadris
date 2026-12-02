#![cfg(feature = "alloc")]

use hadris_storage::{BlockIndex, BlockSize, MemDevice};

const BLOCK: usize = 16;
const BLOCKS: usize = 64;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn device() -> MemDevice<Vec<u8>> {
    MemDevice::new(
        (0..BLOCKS * BLOCK).map(|i| i as u8).collect(),
        BlockSize::new(BLOCK as u32).unwrap(),
    )
}

#[allow(unused_macros)]
macro_rules! model_test {
    ($block_on:expr) => {{
        for capacity in [1, 2, 3, 7, 16, 100] {
            for seed in 1..40u64 {
                let mut model = device().get_ref().clone();
                let mut cache = Cache::new(device(), capacity);
                let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                for step in 0..300 {
                    let first = rng.below(BLOCKS);
                    let count = 1 + rng.below((BLOCKS - first).min(20));
                    let range = first * BLOCK..(first + count) * BLOCK;
                    match rng.below(5) {
                        0 | 1 => {
                            let fill = (rng.next() as u8) | 1;
                            let data = vec![fill; count * BLOCK];
                            $block_on(cache.write_blocks(BlockIndex::new(first as u64), &data))
                                .unwrap();
                            model[range].copy_from_slice(&data);
                        }
                        2 | 3 => {
                            let mut buf = vec![0; count * BLOCK];
                            $block_on(cache.read_blocks(BlockIndex::new(first as u64), &mut buf))
                                .unwrap();
                            assert_eq!(
                                buf, model[range],
                                "capacity {capacity} seed {seed} step {step}"
                            );
                        }
                        _ => {
                            $block_on(cache.flush()).unwrap();
                            assert!(!cache.is_dirty());
                            assert_eq!(cache.get_ref().get_ref(), &model);
                        }
                    }
                }
                let device = $block_on(cache.finish()).unwrap();
                assert_eq!(device.get_ref(), &model, "capacity {capacity} seed {seed}");
            }
        }
    }};
}

/// Counts the device calls a cache makes.
#[allow(dead_code)]
struct Counting {
    inner: MemDevice<Vec<u8>>,
    reads: usize,
    writes: usize,
    refuse_writes: bool,
}

impl Default for Counting {
    fn default() -> Self {
        Self {
            inner: device(),
            reads: 0,
            writes: 0,
            refuse_writes: false,
        }
    }
}

impl hadris_io::ErrorType for Counting {
    type Error = core::convert::Infallible;
}

#[cfg(feature = "sync")]
mod sync {
    use super::*;
    use hadris_io::Error;
    use hadris_storage::sync::{BlockDevice, ByteView, Cache};

    impl BlockDevice for Counting {
        fn block_size(&self) -> BlockSize {
            self.inner.block_size()
        }

        fn block_count(&self) -> u64 {
            self.inner.block_count()
        }

        fn writable(&self) -> bool {
            self.inner.writable()
        }

        fn read_blocks(
            &mut self,
            first: BlockIndex,
            buf: &mut [u8],
        ) -> Result<(), Error<Self::Error>> {
            self.reads += 1;
            self.inner.read_blocks(first, buf)
        }

        fn write_blocks(
            &mut self,
            first: BlockIndex,
            buf: &[u8],
        ) -> Result<(), Error<Self::Error>> {
            self.writes += 1;
            if self.refuse_writes {
                return Err(hadris_io::ErrorKind::ReadOnly.into());
            }
            self.inner.write_blocks(first, buf)
        }
    }

    fn run<T>(value: T) -> T {
        value
    }

    #[test]
    fn cache_matches_a_plain_device() {
        model_test!(run);
    }

    #[test]
    fn refused_eviction_keeps_the_loaded_run() {
        let mut cache = Cache::new(Counting::default(), 3);
        for index in [7, 2, 3, 4] {
            cache
                .write_blocks(BlockIndex::new(index), &[9; BLOCK])
                .unwrap();
        }
        cache.get_mut().refuse_writes = true;

        let mut buf = [0; 2 * BLOCK];
        cache.read_blocks(BlockIndex::new(0), &mut buf).unwrap();
        assert_eq!(buf, device().get_ref()[..2 * BLOCK]);
        assert_eq!(cache.get_ref().reads, 1);
        assert!(cache.is_dirty());
    }

    #[test]
    fn invalid_sync_requests_reach_the_device() {
        use hadris_io::ErrorKind;

        let mut cache = Cache::new(Counting::default(), 4);
        let first = BlockIndex::new(0);
        assert_eq!(
            cache
                .read_blocks(first, &mut [0; BLOCK - 1])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput,
        );
        assert_eq!(cache.get_ref().reads, 1);

        cache.write_blocks(first, &[1; BLOCK]).unwrap();
        cache.write_blocks(first, &[2; BLOCK]).unwrap();
        assert!(cache.is_dirty());
        assert_eq!(
            cache
                .write_blocks(first, &[3; BLOCK + 1])
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput,
        );
        assert_eq!(cache.get_ref().writes, 3);
        assert!(!cache.is_dirty());
        assert_eq!(&cache.get_ref().inner.get_ref()[..BLOCK], &[2; BLOCK]);
    }

    #[test]
    fn flush_writes_each_dirty_run_once() {
        let counting = Counting::default();
        let mut cache = Cache::new(counting, 32);
        cache.write_blocks(BlockIndex::new(0), &[1; BLOCK]).unwrap();
        for index in (4..12).chain(20..23) {
            cache
                .write_blocks(BlockIndex::new(index), &[2; BLOCK])
                .unwrap();
        }
        let before = cache.get_ref().writes;
        cache.flush().unwrap();
        assert_eq!(cache.get_ref().writes - before, 2);
        assert!(!cache.is_dirty());
    }

    #[test]
    fn misses_are_read_in_runs_and_large_requests_bypass() {
        let counting = Counting::default();
        let mut cache = Cache::new(counting, 16);
        let mut buf = [0; 8 * BLOCK];
        cache
            .read_blocks(BlockIndex::new(0), &mut buf[..BLOCK])
            .unwrap();
        cache
            .read_blocks(BlockIndex::new(4), &mut buf[..BLOCK])
            .unwrap();
        let before = cache.get_ref().reads;
        cache.read_blocks(BlockIndex::new(0), &mut buf).unwrap();
        assert_eq!(cache.get_ref().reads - before, 2);

        cache.write_blocks(BlockIndex::new(0), &[9; BLOCK]).unwrap();
        cache.write_blocks(BlockIndex::new(3), &[7; BLOCK]).unwrap();
        let mut big = [0; 16 * BLOCK];
        let before = cache.get_ref().reads;
        cache.read_blocks(BlockIndex::new(0), &mut big).unwrap();
        assert_eq!(cache.get_ref().reads - before, 1);
        assert_eq!(&big[3 * BLOCK..4 * BLOCK], &[7; BLOCK]);

        let before = cache.get_ref().writes;
        cache
            .write_blocks(BlockIndex::new(0), &[5; 16 * BLOCK])
            .unwrap();
        assert_eq!(
            cache.get_ref().writes - before,
            2,
            "dirty block 3, then the bypass"
        );
        assert!(!cache.is_dirty());
        cache
            .read_blocks(BlockIndex::new(3), &mut buf[..BLOCK])
            .unwrap();
        assert_eq!(&buf[..BLOCK], &[5; BLOCK]);
    }

    #[test]
    fn get_mut_rereads_clean_blocks_and_keeps_dirty_ones() {
        let mut cache = Cache::new(device(), 8);
        assert_eq!(cache.capacity(), 8);
        let mut buf = [0; BLOCK];
        cache.read_blocks(BlockIndex::new(1), &mut buf).unwrap();
        cache.write_blocks(BlockIndex::new(2), &[5; BLOCK]).unwrap();
        cache.write_blocks(BlockIndex::new(3), &[6; BLOCK]).unwrap();
        cache.get_mut().get_mut()[BLOCK..4 * BLOCK].fill(9);
        cache.read_blocks(BlockIndex::new(1), &mut buf).unwrap();
        assert_eq!(buf, [9; BLOCK]);
        cache.read_blocks(BlockIndex::new(3), &mut buf).unwrap();
        assert_eq!(buf, [6; BLOCK]);
        let device = cache.finish().unwrap();
        assert_eq!(&device.get_ref()[3 * BLOCK..4 * BLOCK], &[6; BLOCK]);
    }

    #[test]
    fn byte_view_reads_a_partial_block_once() {
        let mut view = ByteView::new(Counting::default());
        let mut byte = [0; 1];
        for offset in 0..BLOCK as u64 {
            view.read_at(offset, &mut byte).unwrap();
            assert_eq!(byte[0], offset as u8);
        }
        assert_eq!(view.get_ref().reads, 1);
        for offset in 0..BLOCK as u64 {
            view.write_at(offset, &[0xAA]).unwrap();
        }
        assert_eq!((view.get_ref().reads, view.get_ref().writes), (1, BLOCK));
        view.write_at(0, &[7; 2 * BLOCK]).unwrap();
        view.read_at(1, &mut byte).unwrap();
        assert_eq!(byte[0], 7);
        assert_eq!(view.get_ref().reads, 2);
        view.get_mut().inner.get_mut()[1] = 9;
        view.read_at(1, &mut byte).unwrap();
        assert_eq!((byte[0], view.get_ref().reads), (9, 3));
    }
}

#[cfg(feature = "async")]
mod async_ {
    use super::*;
    use hadris_storage::async_::{BlockDevice, ByteView, Cache};

    fn block_on<F: core::future::Future>(future: F) -> F::Output {
        let mut context = core::task::Context::from_waker(core::task::Waker::noop());
        let mut future = core::pin::pin!(future);
        loop {
            if let core::task::Poll::Ready(out) = future.as_mut().poll(&mut context) {
                return out;
            }
        }
    }

    #[test]
    fn cache_matches_a_plain_device() {
        model_test!(block_on);
    }

    #[test]
    fn refused_eviction_rereads_the_rest_of_the_run() {
        let mut cache = Cache::new(Counting::default(), 3);
        for index in [7, 2, 3, 4] {
            block_on(cache.write_blocks(BlockIndex::new(index), &[9; BLOCK])).unwrap();
        }
        cache.get_mut().refuse_writes = true;

        let mut buf = [0; 2 * BLOCK];
        block_on(cache.read_blocks(BlockIndex::new(0), &mut buf)).unwrap();
        assert_eq!(buf, device().get_ref()[..2 * BLOCK]);
        assert_eq!(cache.get_ref().reads, 2);
        assert!(cache.is_dirty());
    }

    #[test]
    fn flush_writes_each_dirty_run_once() {
        let counting = Counting::default();
        let mut cache = Cache::new(counting, 32);
        block_on(cache.write_blocks(BlockIndex::new(0), &[1; BLOCK])).unwrap();
        for index in (4..12).chain(20..23) {
            block_on(cache.write_blocks(BlockIndex::new(index), &[2; BLOCK])).unwrap();
        }
        let before = cache.get_ref().writes;
        block_on(cache.flush()).unwrap();
        assert_eq!(cache.get_ref().writes - before, 2);
        assert!(!cache.is_dirty());
    }

    #[test]
    fn misses_are_read_in_runs_and_large_requests_bypass() {
        let counting = Counting::default();
        let mut cache = Cache::new(counting, 16);
        let mut buf = [0; 8 * BLOCK];
        block_on(cache.read_blocks(BlockIndex::new(0), &mut buf[..BLOCK])).unwrap();
        block_on(cache.read_blocks(BlockIndex::new(4), &mut buf[..BLOCK])).unwrap();
        let before = cache.get_ref().reads;
        block_on(cache.read_blocks(BlockIndex::new(0), &mut buf)).unwrap();
        assert_eq!(cache.get_ref().reads - before, 2);

        block_on(cache.write_blocks(BlockIndex::new(0), &[9; BLOCK])).unwrap();
        block_on(cache.write_blocks(BlockIndex::new(3), &[7; BLOCK])).unwrap();
        let mut big = [0; 16 * BLOCK];
        let before = cache.get_ref().reads;
        block_on(cache.read_blocks(BlockIndex::new(0), &mut big)).unwrap();
        assert_eq!(cache.get_ref().reads - before, 1);
        assert_eq!(&big[3 * BLOCK..4 * BLOCK], &[7; BLOCK]);

        let before = cache.get_ref().writes;
        block_on(cache.write_blocks(BlockIndex::new(0), &[5; 16 * BLOCK])).unwrap();
        assert_eq!(
            cache.get_ref().writes - before,
            2,
            "dirty block 3, then the bypass"
        );
        assert!(!cache.is_dirty());
        block_on(cache.read_blocks(BlockIndex::new(3), &mut buf[..BLOCK])).unwrap();
        assert_eq!(&buf[..BLOCK], &[5; BLOCK]);
    }

    #[test]
    fn get_mut_rereads_clean_blocks_and_keeps_dirty_ones() {
        let mut cache = Cache::new(device(), 8);
        assert_eq!(cache.capacity(), 8);
        let mut buf = [0; BLOCK];
        block_on(cache.read_blocks(BlockIndex::new(1), &mut buf)).unwrap();
        block_on(cache.write_blocks(BlockIndex::new(2), &[5; BLOCK])).unwrap();
        block_on(cache.write_blocks(BlockIndex::new(3), &[6; BLOCK])).unwrap();
        cache.get_mut().get_mut()[BLOCK..4 * BLOCK].fill(9);
        block_on(cache.read_blocks(BlockIndex::new(1), &mut buf)).unwrap();
        assert_eq!(buf, [9; BLOCK]);
        block_on(cache.read_blocks(BlockIndex::new(3), &mut buf)).unwrap();
        assert_eq!(buf, [6; BLOCK]);
        let device = block_on(cache.finish()).unwrap();
        assert_eq!(&device.get_ref()[3 * BLOCK..4 * BLOCK], &[6; BLOCK]);
        let operation = hadris_storage::async_::CacheOperation::<()>::default();
        assert!(format!("{operation:?}").starts_with("CacheOperation"));
        let operation = hadris_storage::async_::ReadAheadOperation::<()>::default();
        assert!(format!("{operation:?}").starts_with("ReadAheadOperation"));
    }

    #[test]
    fn byte_view_reads_a_partial_block_once() {
        let mut view = ByteView::new(Counting::default());
        let mut byte = [0; 1];
        for offset in 0..BLOCK as u64 {
            block_on(view.read_at(offset, &mut byte)).unwrap();
            assert_eq!(byte[0], offset as u8);
        }
        assert_eq!(view.get_ref().reads, 1);
        for offset in 0..BLOCK as u64 {
            block_on(view.write_at(offset, &[0xAA])).unwrap();
        }
        assert_eq!((view.get_ref().reads, view.get_ref().writes), (1, BLOCK));
        block_on(view.write_at(0, &[7; 2 * BLOCK])).unwrap();
        block_on(view.read_at(1, &mut byte)).unwrap();
        assert_eq!(byte[0], 7);
        assert_eq!(view.get_ref().reads, 2);
        view.get_mut().inner.get_mut()[1] = 9;
        block_on(view.read_at(1, &mut byte)).unwrap();
        assert_eq!((byte[0], view.get_ref().reads), (9, 3));
    }
}

#[cfg(feature = "async")]
impl hadris_storage::async_::BlockDevice for Counting {
    type State = ();
    fn block_size(&self) -> BlockSize {
        hadris_storage::async_::BlockDevice::block_size(&self.inner)
    }
    fn block_count(&self) -> u64 {
        hadris_storage::async_::BlockDevice::block_count(&self.inner)
    }
    fn writable(&self) -> bool {
        true
    }
    fn poll_read_blocks(
        &mut self,
        state: &mut (),
        cx: &mut core::task::Context<'_>,
        first: BlockIndex,
        buf: &mut [u8],
    ) -> core::task::Poll<Result<(), hadris_io::Error<Self::Error>>> {
        self.reads += 1;
        hadris_storage::async_::BlockDevice::poll_read_blocks(
            &mut self.inner,
            state,
            cx,
            first,
            buf,
        )
    }
    fn poll_write_blocks(
        &mut self,
        state: &mut (),
        cx: &mut core::task::Context<'_>,
        first: BlockIndex,
        buf: &[u8],
    ) -> core::task::Poll<Result<(), hadris_io::Error<Self::Error>>> {
        self.writes += 1;
        if self.refuse_writes {
            return core::task::Poll::Ready(Err(hadris_io::ErrorKind::ReadOnly.into()));
        }
        hadris_storage::async_::BlockDevice::poll_write_blocks(
            &mut self.inner,
            state,
            cx,
            first,
            buf,
        )
    }
    fn cancel(&mut self, _: &mut ()) {}
}
