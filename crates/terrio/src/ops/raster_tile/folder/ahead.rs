//! Tiles rendered from the source ahead of [`Generator::visit`], several at a time.
//!
//! The source and the sink stay on the calling thread: a worker that needs pixels sends it the read
//! and waits for the answer. The workers are threads of their own that use none of the pool's, so a
//! read that needs the pool always finds it free. Each tile makes the reads, and gets the pixels,
//! it would alone.
use super::*;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, mpsc};

/// Working memory of the tiles rendered at once, at most (a larger tile is rendered alone).
const MAX_BYTES: usize = 128 << 20;

/// [`MAX_BYTES`], which a test lowers.
fn max_bytes() -> usize {
    #[cfg(all(test, not(target_family = "wasm")))]
    return tests::HELD_LIMIT.with(std::cell::Cell::get);
    #[cfg(not(all(test, not(target_family = "wasm"))))]
    MAX_BYTES
}

/// Working memory for `pixels` pixels of a source: as read, and as Float64 colors and densities.
fn working_bytes(pixels: usize, bands: usize) -> usize {
    pixels.saturating_mul(bands).saturating_mul(24)
}

/// How many tiles of `size` pixels a side to render at once given `threads` and `usable` memory.
fn workers_for(size: usize, bands: usize, threads: usize, usable: Option<u64>) -> usize {
    if cfg!(target_family = "wasm") || crate::ops::strips::strips_in_turn(usable) {
        return 1;
    }
    threads.min(MAX_BYTES / working_bytes(size.saturating_mul(size), bands).max(1)).max(1)
}

/// How many tiles of `size` pixels a side to render at once; 1 to render them in turn.
pub(super) fn workers(size: usize, bands: usize) -> usize {
    workers_for(size, bands, crate::par::threads(), crate::usable_memory())
}

/// A tile visited without children.
pub(super) enum Leaf {
    /// Already in the output.
    Existing,
    /// Rendered and encoded (`None` when blank and skipped).
    Rendered(Box<Rendered>, Option<Vec<u8>>),
}

type Read = Box<dyn FnOnce(&mut dyn WarpSource) + Send>;

pub(super) enum Event {
    /// Tile number, working memory of the window, and the read, which answers the worker itself.
    Read(usize, usize, Read),
    /// Lazy per-dataset mask probe answered and cached on the calling thread.
    HasMask(mpsc::SyncSender<Result<bool>>),
    Done(usize, Box<Done>),
}

/// A tile (or the panic of its rendering) and the warnings it raised, which are kept per thread.
pub(super) struct Done(std::thread::Result<Result<Leaf>>, Vec<String>);

pub(super) struct Job {
    number: usize,
    cell: TileCell,
    name: String,
}

/// What the workers share.
pub(super) struct Shared<'a> {
    pub settings: &'a Settings<'a>,
    pub info: &'a WarpSourceInfo,
    pub overview_transforms: Vec<Option<[f64; 6]>>,
    pub fixed_alpha: bool,
    /// Bands of the source, three for a palette, whose colors are rendered.
    pub bands: usize,
    #[cfg(not(target_family = "wasm"))]
    pub caller: crate::par::CallerSettings,
}

/// Renders the tiles of `jobs` until the calling thread drops its end.
pub(super) fn work(shared: &Shared, jobs: &Mutex<mpsc::Receiver<Job>>, events: mpsc::Sender<Event>) {
    loop {
        let job = jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).recv();
        let Ok(Job { number, cell, name }) = job else { return };
        let render = || {
            let s = shared.settings;
            let method = s.methods[usize::from(cell.zoom != s.max_zoom)];
            let mut source = RemoteSource { shared, number, events: &events };
            let rendered = render(&mut source, shared.info, s, &cell, method)?;
            let bytes = encode(s, shared.fixed_alpha, &name, &rendered)?;
            #[cfg(test)]
            crate::warnings::warn("a tile was rendered ahead".into());
            Ok(Leaf::Rendered(Box::new(rendered), bytes))
        };
        // One thread a tile: the tiles are what runs in parallel.
        let render = || crate::par::with_thread_limit(1, render);
        #[cfg(not(target_family = "wasm"))]
        let render = || shared.caller.run(render);
        // A panic goes on in the calling thread, which would otherwise wait for this tile.
        let (done, warnings) = crate::warnings::capture(|| std::panic::catch_unwind(std::panic::AssertUnwindSafe(render)));
        if events.send(Event::Done(number, Box::new(Done(done, warnings)))).is_err() {
            return;
        }
    }
}

/// The source, read by the calling thread.
struct RemoteSource<'a> {
    shared: &'a Shared<'a>,
    number: usize,
    events: &'a mpsc::Sender<Event>,
}

impl RemoteSource<'_> {
    fn ask_bytes<R: Send + 'static>(
        &self,
        bytes: usize,
        read: impl FnOnce(&mut dyn WarpSource) -> Result<R> + Send + 'static,
    ) -> Result<R> {
        let stopped = || Error::InvalidData("tile generation stopped".into());
        let (reply, answer) = mpsc::sync_channel(1);
        let read: Read = Box::new(move |source| drop(reply.send(read(source))));
        self.events.send(Event::Read(self.number, bytes, read)).map_err(|_| stopped())?;
        answer.recv().map_err(|_| stopped())?
    }
}

impl WarpSource for RemoteSource<'_> {
    fn info(&mut self) -> Result<WarpSourceInfo> {
        Ok(self.shared.info.clone())
    }
    fn has_mask(&mut self) -> Result<bool> {
        let stopped = || Error::InvalidData("tile generation stopped".into());
        let (reply, answer) = mpsc::sync_channel(1);
        self.events.send(Event::HasMask(reply)).map_err(|_| stopped())?;
        answer.recv().map_err(|_| stopped())?
    }
    fn read_mask(&mut self, window: Window, overview: Option<usize>) -> Result<Option<Vec<u8>>> {
        let bytes = window.width.saturating_mul(window.height);
        self.ask_bytes(bytes, move |source| source.read_mask(window, overview))
    }
    fn overview_geo_transform(&mut self, overview: usize) -> Option<[f64; 6]> {
        self.shared.overview_transforms.get(overview).copied().flatten()
    }
    fn read_window(&mut self, window: Window, options: &WindowOptions) -> Result<RasterDataset> {
        let options = options.clone();
        let bytes = working_bytes(window.width.saturating_mul(window.height), self.shared.bands);
        self.ask_bytes(bytes, move |source| source.read_window(window, &options))
    }
}

/// The calling thread's end: hands out the tiles in the order they are visited.
pub(super) struct Ahead<'a> {
    leaves: Leaves<'a>,
    workers: usize,
    jobs: mpsc::Sender<Job>,
    events: mpsc::Receiver<Event>,
    /// The next tiles to visit, `None` while they are rendered; `first` is the number of the front one.
    queue: VecDeque<Option<(Result<Leaf>, Vec<String>)>>,
    first: usize,
    /// Working memory of the windows each tile being rendered has read so far.
    held: HashMap<usize, usize>,
    /// Reads put off until others have finished with their windows.
    deferred: VecDeque<(usize, usize, Read)>,
    /// Cached result of `source.has_mask()`, probed lazily when a worker asks.
    masked: Option<bool>,
}

impl<'a> Ahead<'a> {
    pub(super) fn new(leaves: Leaves<'a>, workers: usize, jobs: mpsc::Sender<Job>, events: mpsc::Receiver<Event>) -> Self {
        let (queue, held, deferred) = Default::default();
        Self { leaves, workers, jobs, events, queue, first: 0, held, deferred, masked: None }
    }

    /// The next tile without children, reading for the workers until it is there.
    pub(super) fn next(&mut self, source: &mut dyn WarpSource, sink: &mut dyn FolderSink, s: &Settings) -> Result<Leaf> {
        while self.queue.len() < 2 * self.workers
            && let Some((level, column, row)) = self.leaves.next()
        {
            let cell = self.leaves.plan.levels[level].cell(column, row, s.options.convention);
            let name = s.name(&cell);
            let known = match sink.exists(&name) {
                Ok(false) => {
                    let job = Job { number: self.first + self.queue.len(), cell, name };
                    self.jobs.send(job).map_err(|_| Error::InvalidData("the tile workers stopped".into()))?;
                    None
                }
                Ok(true) => Some((Ok(Leaf::Existing), Vec::new())),
                Err(e) => Some((Err(e), Vec::new())),
            };
            self.queue.push_back(known);
        }
        while matches!(self.queue.front(), Some(None)) {
            match self.events.recv().map_err(|_| Error::InvalidData("the tile workers stopped".into()))? {
                Event::Read(number, bytes, read) => self.deferred.push_back((number, bytes, read)),
                Event::HasMask(reply) => {
                    let result = match self.masked {
                        Some(masked) => Ok(masked),
                        None => source.has_mask().inspect(|&masked| self.masked = Some(masked)),
                    };
                    drop(reply.send(result));
                }
                Event::Done(number, done) => {
                    self.held.remove(&number);
                    let Done(leaf, warnings) = *done;
                    let leaf = leaf.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                    self.queue[number - self.first] = Some((leaf, warnings));
                }
            }
            self.answer(source);
        }
        self.first += 1;
        let (leaf, warnings) = self.queue.pop_front().flatten().ok_or_else(|| Error::InvalidData("no tile left to render".into()))?;
        warnings.into_iter().for_each(crate::warnings::warn);
        leaf
    }

    /// Does the reads of the tiles that hold a window already, which end soonest, and those whose
    /// windows fit in [`MAX_BYTES`] with the ones held. The others wait for a tile to end: one that
    /// holds a window is never kept waiting.
    fn answer(&mut self, source: &mut dyn WarpSource) {
        loop {
            let held: usize = self.held.values().sum();
            let room = |bytes: usize| held == 0 || held.saturating_add(bytes) <= max_bytes();
            let ready = |(number, bytes, _): &(usize, usize, Read)| self.held.contains_key(number) || room(*bytes);
            let next = self.deferred.iter().position(ready).and_then(|i| self.deferred.remove(i));
            let Some((number, bytes, read)) = next else { return };
            let entry = self.held.entry(number).or_insert(0);
            *entry = entry.saturating_add(bytes);
            read(source);
        }
    }
}

/// The tiles without children, in the order [`Generator::visit`] reaches them.
pub(super) struct Leaves<'a> {
    plan: &'a TilePlan,
    options: &'a TileOptions,
    roots: Box<dyn Iterator<Item = (usize, u64, u64)> + 'a>,
    stack: Vec<(usize, u64, u64)>,
}

impl<'a> Leaves<'a> {
    pub(super) fn new(plan: &'a TilePlan, options: &'a TileOptions) -> Self {
        Self { plan, options, roots: Box::new(roots(plan, options)), stack: Vec::new() }
    }
}

impl Iterator for Leaves<'_> {
    type Item = (usize, u64, u64);
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (i, column, row) = self.stack.pop().or_else(|| self.roots.next())?;
            let Some(c) = children(self.plan, self.options, i) else { return Some((i, column, row)) };
            for (dx, dy) in QUADRANTS.into_iter().rev() {
                let (x, y) = (2 * column + dx, 2 * row + dy);
                if self.plan.levels[c].contains(x, y) {
                    self.stack.push((c, x, y));
                }
            }
        }
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    thread_local! {
        /// Stands for [`MAX_BYTES`].
        pub(super) static HELD_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_BYTES) };
    }

    #[derive(Default)]
    struct Collect {
        tiles: Vec<(String, Vec<u8>)>,
        present: Vec<String>,
        fail_after: Option<usize>,
    }
    impl FolderSink for Collect {
        fn exists(&mut self, name: &str) -> Result<bool> {
            Ok(self.present.iter().any(|n| n == name))
        }
        fn put(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
            if self.fail_after == Some(self.tiles.len()) {
                return Err(Error::InvalidData("the disk is full".into()));
            }
            self.tiles.push((name.into(), bytes.into()));
            Ok(())
        }
    }

    /// Counts reads, all on the thread that made it, and stops at one of them.
    struct Source {
        inner: crate::LazyRaster,
        mask: bool,
        reads: usize,
        fail_at: Option<usize>,
        panics: bool,
        thread: std::thread::ThreadId,
    }
    impl WarpSource for Source {
        fn info(&mut self) -> Result<WarpSourceInfo> {
            WarpSource::info(&mut self.inner)
        }
        fn read_mask(&mut self, w: Window, _: Option<usize>) -> Result<Option<Vec<u8>>> {
            assert_eq!(std::thread::current().id(), self.thread);
            let at = |x: usize, y: usize| if (x / 9 + y / 7).is_multiple_of(5) { 0 } else { 255 };
            Ok(self.mask.then(|| (w.y..w.y + w.height).flat_map(|y| (w.x..w.x + w.width).map(move |x| at(x, y))).collect()))
        }
        fn read_window(&mut self, window: Window, options: &WindowOptions) -> Result<RasterDataset> {
            assert_eq!(std::thread::current().id(), self.thread);
            self.reads += 1;
            if self.fail_at == Some(self.reads) {
                assert!(!self.panics, "the reader panicked");
                return Err(Error::InvalidData("the server went away".into()));
            }
            self.inner.read_window(window, options)
        }
    }

    fn source(bands: usize, dtype: DataType, nodata: bool, mask: bool) -> Source {
        let (cols, rows) = (60, 50);
        let config = crate::raster::RasterConfig {
            cols,
            rows,
            bands,
            data_type: dtype,
            x_min: 500_000.0,
            y_min: 4_800_000.0,
            cell_size: 10.0,
            nodata: 0.0,
            ..Default::default()
        };
        let values = (0..cols * rows * bands).map(|i| if i % 500 < 90 { 0.0 } else { (i * 7919 % 251) as f64 }).collect();
        let mut ds = RasterDataset::new(crate::raster::Raster::from_data(config, values).unwrap(), nodata);
        ds.raster.crs = SpatialRef::from_epsg(32631).unwrap().to_crs_info();
        let thread = std::thread::current().id();
        Source { inner: ds.into(), mask, reads: 0, fail_at: None, panics: false, thread }
    }

    fn options(format: &str, scheme: &str, method: &str) -> TileOptions {
        let grid = GridOptions { tile_size: 16, min_zoom: (scheme != "raster").then_some(15), ..Default::default() };
        TileOptions { format: format.into(), tiling_scheme: scheme.into(), resampling: method.into(), grid, ..Default::default() }
    }

    /// The same tiles, bytes, order, reads and counts as in turn, whatever the kind of tile, with
    /// room for every window and for one.
    #[test]
    fn tiles_rendered_ahead_are_those_rendered_in_turn() {
        let formats = [("PNG", 3, DataType::U8), ("PNG", 1, DataType::U8), ("GTiff", 2, DataType::F32), ("GTiff", 1, DataType::U16)];
        let schemes = [("WebMercatorQuad", "cubic"), ("raster", "nearest"), ("WorldCRS84Quad", "average")];
        let validity = [(false, false), (true, false), (false, true)];
        for case in 0..formats.len() * schemes.len() * validity.len() {
            let (format, bands, dtype) = formats[case / 9];
            let ((nodata, mask), (scheme, method)) = (validity[case / 3 % 3], schemes[case % 3]);
            let overview_source = if case % 2 == 0 { OverviewSource::Tiles } else { OverviewSource::Source };
            let options = TileOptions { overview_source, skip_blank: case % 4 < 2, ..options(format, scheme, method) };
            let run = |threads: usize, limit: usize, present: &[String]| {
                let mut from = source(bands, dtype, nodata, mask);
                let mut to = Collect { present: present.to_vec(), ..Default::default() };
                HELD_LIMIT.with(|l| l.set(limit));
                let report = crate::par::with_thread_limit(threads, || generate(&mut from, &options, &mut to)).unwrap();
                HELD_LIMIT.with(|l| l.set(MAX_BYTES));
                (to.tiles, from.reads, format!("{report:?}"))
            };
            let label = format!("{format} {bands} {nodata} {mask} {scheme} {overview_source:?} {}", options.skip_blank);
            let alone = run(1, MAX_BYTES, &[]);
            assert!(alone.0.len() > 4, "{label}: {}", alone.2);
            assert!(run(4, MAX_BYTES, &[]) == alone, "{label}");
            // A resumed run, with tiles of every level already there.
            let present: Vec<String> = alone.0.iter().step_by(3).map(|(name, _)| name.clone()).collect();
            assert!(run(4, 1, &present) == run(1, MAX_BYTES, &present), "{label}, resumed");
        }
        assert_eq!(workers_for(32, 3, 4, None), 4);
        assert_eq!(workers_for(8192, 3, 4, None), 1);
        assert_eq!(workers_for(32, 3, 4, Some(512 << 20)), 1);
        assert_eq!(workers_for(32, 3, 1, None), 1);
        let expected = if crate::ops::strips::strips_in_turn(crate::usable_memory()) { 1 } else { crate::par::pool_threads().min(4) };
        assert_eq!(crate::par::with_thread_limit(4, || workers(32, 3)), expected);
        assert_eq!(crate::par::with_thread_limit(4, || workers(8192, 3)), 1);
    }

    /// Warnings are kept per thread: those raised while a tile is rendered reach the caller.
    #[test]
    fn warnings_of_the_tiles_rendered_ahead_reach_the_caller() {
        let options = options("PNG", "WebMercatorQuad", "cubic");
        let run = |threads| {
            let mut to = Collect::default();
            let mut from = source(3, DataType::U8, false, false);
            let tiles = || crate::par::with_thread_limit(threads, || generate(&mut from, &options, &mut to)).unwrap();
            let (_, warnings) = crate::warnings::capture(tiles);
            warnings.iter().filter(|w| *w == "a tile was rendered ahead").count()
        };
        let expected = usize::from(crate::par::with_thread_limit(4, || workers(16, 3)) >= 2);
        assert_eq!((run(1), run(4)), (0, expected));
    }

    /// Windows wait for room, except those of a tile that holds one: it would keep it for as long.
    #[test]
    fn windows_held_at_once_stay_within_the_limit() {
        let served = std::sync::Arc::new(Mutex::new(Vec::new()));
        let plan = TilePlan { max_zoom: 0, crs: None, levels: Vec::new() };
        let options = TileOptions::default();
        let mut ahead = Ahead::new(Leaves::new(&plan, &options), 4, mpsc::channel().0, mpsc::channel().1);
        let mut from = source(1, DataType::U8, false, false);
        let mut ask = |ahead: &mut Ahead, asked: &[(usize, usize)]| {
            for &(number, bytes) in asked {
                let served = served.clone();
                ahead.deferred.push_back((number, bytes, Box::new(move |_| served.lock().unwrap().push(number))));
            }
            ahead.answer(&mut from);
            std::mem::take(&mut *served.lock().unwrap())
        };
        assert_eq!(ask(&mut ahead, &[(0, 80 << 20), (1, 80 << 20), (2, 80 << 20)]), [0]);
        assert_eq!(ask(&mut ahead, &[(3, 80 << 20), (0, 80 << 20)]), [0], "the second window of a tile passes before new tiles");
        ahead.held.remove(&0);
        assert_eq!(ask(&mut ahead, &[]), [1]);
        ahead.held.remove(&1);
        assert_eq!(ask(&mut ahead, &[]), [2]);
        ahead.held.remove(&2);
        assert_eq!(ask(&mut ahead, &[]), [3]);
        ahead.held.remove(&3);
        // Follow-up reads for a held tile add to its reserved memory rather than replacing it.
        assert_eq!(ask(&mut ahead, &[(4, 48 << 20), (4, 48 << 20), (5, 48 << 20)]), [4, 4]);
        ahead.held.remove(&4);
        assert_eq!(ask(&mut ahead, &[]), [5]);
    }

    /// A fully resumed PNG run never probes source pixels or masks.
    #[test]
    fn fully_resumed_png_run_does_not_probe_source_mask() {
        struct Unreadable(WarpSourceInfo);
        impl WarpSource for Unreadable {
            fn info(&mut self) -> Result<WarpSourceInfo> {
                Ok(self.0.clone())
            }
            fn read_mask(&mut self, _: Window, _: Option<usize>) -> Result<Option<Vec<u8>>> {
                Err(Error::InvalidData("mask should not be probed on a resumed run".into()))
            }
            fn read_window(&mut self, _: Window, _: &WindowOptions) -> Result<RasterDataset> {
                Err(Error::InvalidData("pixels should not be read on a resumed run".into()))
            }
        }
        let options = options("PNG", "WebMercatorQuad", "cubic");
        let mut from = source(3, DataType::U8, false, false);
        let mut initial = Collect::default();
        crate::par::with_thread_limit(1, || generate(&mut from, &options, &mut initial)).unwrap();
        let present: Vec<String> = initial.tiles.iter().map(|(name, _)| name.clone()).collect();
        let mut probe_failing = Unreadable(from.info().unwrap());
        let mut resumed = Collect { present, ..Default::default() };
        let report = crate::par::with_thread_limit(4, || generate(&mut probe_failing, &options, &mut resumed)).unwrap();
        assert_eq!(report.written, 0);
        assert_eq!(report.resumed as usize, initial.tiles.len());
    }

    /// An overview with its own mask on a raster without a base mask matches sequential output.
    #[test]
    fn overview_only_mask_matches_sequential_output() {
        struct OverviewMasked {
            inner: crate::LazyRaster,
            overview_masks_read: usize,
        }
        impl WarpSource for OverviewMasked {
            fn info(&mut self) -> Result<WarpSourceInfo> {
                let mut info = WarpSource::info(&mut self.inner)?;
                let (w, h) = (info.raster.raster.cols, info.raster.raster.rows);
                info.overviews = vec![(w / 2, h / 2)];
                Ok(info)
            }
            fn has_mask(&mut self) -> Result<bool> {
                Ok(false)
            }
            fn read_mask(&mut self, w: Window, overview: Option<usize>) -> Result<Option<Vec<u8>>> {
                if overview.is_none() {
                    return Ok(None);
                }
                self.overview_masks_read += 1;
                let at = |x: usize, y: usize| if (x + y).is_multiple_of(2) { 0 } else { 255 };
                Ok(Some((w.y..w.y + w.height).flat_map(|y| (w.x..w.x + w.width).map(move |x| at(x, y))).collect()))
            }
            fn read_window(&mut self, window: Window, options: &WindowOptions) -> Result<RasterDataset> {
                if options.overview.is_none() {
                    return self.inner.read_window(window, options);
                }
                let header = self.inner.header();
                let cell_size = header.raster.cell_size_x * 2.0;
                let config = crate::raster::RasterConfig {
                    cols: window.width,
                    rows: window.height,
                    bands: header.raster.bands,
                    data_type: header.raster.data_type,
                    x_min: header.raster.x_min + window.x as f64 * cell_size,
                    y_min: header.raster.y_min + ((header.raster.rows / 2) - window.y - window.height) as f64 * cell_size,
                    cell_size,
                    nodata: header.raster.nodata,
                    ..Default::default()
                };
                let values = vec![180.0; window.width * window.height * config.bands];
                let mut ds = RasterDataset::new(crate::raster::Raster::from_data(config, values).unwrap(), false);
                ds.raster.crs = header.raster.crs.clone();
                Ok(ds)
            }
        }
        let options = TileOptions {
            overview_source: OverviewSource::Source,
            grid: GridOptions { tile_size: 8, min_zoom: Some(13), max_zoom: Some(15), ..Default::default() },
            ..options("PNG", "WebMercatorQuad", "nearest")
        };
        let run = |threads| {
            let mut from = OverviewMasked { inner: source(3, DataType::U8, false, false).inner, overview_masks_read: 0 };
            let mut to = Collect::default();
            crate::par::with_thread_limit(threads, || generate(&mut from, &options, &mut to)).unwrap();
            (to.tiles, from.overview_masks_read)
        };
        let (alone, masks_1) = run(1);
        let (parallel, masks_4) = run(4);
        assert!(alone.len() > 4 && masks_1 > 0);
        assert_eq!(masks_4, masks_1);
        assert_eq!(parallel, alone);
    }

    /// Already-loaded sources preserve zero-copy plain GeoTIFF rendering and match 1-thread output.
    #[test]
    fn resident_sources_match_sequential_and_preserve_zero_copy() {
        struct Loaded(RasterDataset);
        impl WarpSource for Loaded {
            fn with_dataset(&self, visit: &mut dyn FnMut(&RasterDataset)) -> Result<bool> {
                visit(&self.0);
                Ok(true)
            }
            fn info(&mut self) -> Result<WarpSourceInfo> {
                Ok(WarpSourceInfo { raster: self.0.clone(), overviews: Vec::new() })
            }
            fn read_window(&mut self, _: Window, _: &WindowOptions) -> Result<RasterDataset> {
                panic!("resident plain GeoTIFF source must not copy windows")
            }
        }
        let gtiff = TileOptions { overview_source: OverviewSource::Source, ..options("GTiff", "WebMercatorQuad", "cubic") };
        let ds = source(2, DataType::F32, false, false).inner.dataset().unwrap().clone();
        let run_loaded = |threads| {
            let mut from = Loaded(ds.clone());
            let mut to = Collect::default();
            crate::par::with_thread_limit(threads, || generate(&mut from, &gtiff, &mut to)).unwrap();
            to.tiles
        };
        let alone = run_loaded(1);
        assert!(alone.len() > 4);
        assert_eq!(run_loaded(4), alone);

        let png = options("PNG", "WebMercatorQuad", "cubic");
        let png_ds = source(3, DataType::U8, false, false).inner.dataset().unwrap().clone();
        let run_lazy = |threads| {
            let mut from = crate::LazyRaster::from(png_ds.clone());
            let mut to = Collect::default();
            crate::par::with_thread_limit(threads, || generate(&mut from, &png, &mut to)).unwrap();
            to.tiles
        };
        assert_eq!(run_lazy(4), run_lazy(1));
    }

    /// A failure of the source or of the sink ends the run with its error and no tile after it.
    #[test]
    fn a_failure_stops_the_tiles_rendered_ahead() {
        let options = options("PNG", "WebMercatorQuad", "cubic");
        let run = |fail_at, panics, fail_after| {
            let mut from = Source { fail_at, panics, ..source(3, DataType::U8, false, false) };
            let mut to = Collect { fail_after, ..Default::default() };
            let e = crate::par::with_thread_limit(4, || generate(&mut from, &options, &mut to)).unwrap_err().to_string();
            (e, to.tiles.len())
        };
        assert!(run(Some(3), false, None).0.contains("the server went away"));
        let (e, written) = run(None, false, Some(2));
        assert!(e.contains("the disk is full") && written == 2);
        assert!(std::panic::catch_unwind(|| run(Some(3), true, None)).is_err());
    }
}
