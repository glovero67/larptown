//! Host textures of the registry (`crate::texevents`) used again: one the
//! registry lets go is kept, once no submission may use it any more, and
//! given to the next registry texture of the same host description instead
//! of a new one (`LARP_TEX_REUSE_MB=<mb>`, or `LARP_TEX_AHEAD=1`; off by
//! default).
//!
//! While the world streams the title places thousands of textures a second,
//! and each host texture made for one is a piece cut from a heap and a
//! placed resource (`crate::texheap`): 30 to 35 µs of the driver's on
//! RDNA 2, on the texture thread or, where a drain reached the upload
//! first, on the submitting thread (1500 to 3300 in one frame, 45 to 112
//! ms). The title lets about as many go as it places, of the same few
//! descriptions; a texture kept here is given again with no call at all.
//!
//! What makes it safe:
//! - A texture comes here only through `crate::host::retire`: its keeper
//!   ([`Back`]) is dropped, and the texture put here, once every submission
//!   that may have used it has finished. One taken from here is used by
//!   later submissions only.
//! - Only textures of the registry's own events (not a mip handle's) whose
//!   state is known come here: their resting state, the shader-read state
//!   (every drain leaves them there, and nothing else moves them). The
//!   texture made from one is told so (`Hosted::reused`), and its first
//!   drain moves it to the copy state as it does a drained one.
//! - What it holds is what the texture before it held, as a new texture's
//!   piece does (`crate::texheap`): the levels a placement shows are
//!   uploaded before they are read.
//!
//! The memory: a kept texture holds its piece of a streamed-texture heap.
//! At most the cap is kept; nothing is kept, and what is kept goes, while
//! the card's use with the reserve held free in those heaps is over the
//! target (`crate::cardmem`, the rule by which `crate::mips` drops its kept
//! textures, so `LARP_CARD_SLACK_MB` holds here too); and a texture kept for
//! [`KEPT_FOR`] with none asking for it goes.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_DESC, ID3D12Resource};

/// How long a kept texture waits for a texture of its description.
const KEPT_FOR: Duration = Duration::from_secs(10);

/// The cap with `LARP_TEX_AHEAD=1` and no `LARP_TEX_REUSE_MB`.
const AHEAD_MB: u64 = 256;

/// How often the counts are said.
const SAID_EVERY: Duration = Duration::from_secs(60);

/// `LARP_TEX_REUSE_MB`'s value in MB (at most 16 GB); `None` when unset or
/// not a number.
fn parse_mb(value: Option<&str>) -> Option<u64> {
    value.and_then(|v| v.trim().parse::<u64>().ok()).map(|mb| mb.min(16 << 10))
}

/// The most bytes kept: `LARP_TEX_REUSE_MB`, else [`AHEAD_MB`] with
/// `LARP_TEX_AHEAD=1`, else 0 (off).
fn cap() -> u64 {
    static CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        let mb = parse_mb(std::env::var("LARP_TEX_REUSE_MB").ok().as_deref())
            .unwrap_or(if ahead() { AHEAD_MB } else { 0 });
        if mb > 0 {
            tracing::info!(
                mb,
                "texture reuse: host textures the registry lets go are kept for the next of their description \
                 (LARP_TEX_REUSE_MB / LARP_TEX_AHEAD)"
            );
        }
        mb << 20
    })
}

/// `LARP_TEX_AHEAD=1`: texture reuse at [`AHEAD_MB`] and more texture
/// threads (`crate::texevents`), unless each is set itself.
pub(crate) fn ahead() -> bool {
    static AHEAD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| larp_core::switch::on("LARP_TEX_AHEAD"))
}

/// Whether textures are kept and used again.
pub(crate) fn on() -> bool {
    cap() > 0
}

/// A host description as a key: every field the texture is made from.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Key {
    dimension: i32,
    alignment: u64,
    width: u64,
    height: u32,
    depth: u16,
    mips: u16,
    format: i32,
    samples: (u32, u32),
    layout: i32,
    flags: i32,
}

impl Key {
    pub(crate) fn of(d: &D3D12_RESOURCE_DESC) -> Key {
        Key {
            dimension: d.Dimension.0,
            alignment: d.Alignment,
            width: d.Width,
            height: d.Height,
            depth: d.DepthOrArraySize,
            mips: d.MipLevels,
            format: d.Format.0,
            samples: (d.SampleDesc.Count, d.SampleDesc.Quality),
            layout: d.Layout.0,
            flags: d.Flags.0,
        }
    }
}

/// A kept item, its bytes and since when.
struct Kept<T> {
    item: T,
    bytes: u64,
    at: Instant,
}

/// Kept items by key, each key's oldest first.
struct Store<T> {
    by: HashMap<Key, Vec<Kept<T>>>,
    bytes: u64,
    count: usize,
}

impl<T> Default for Store<T> {
    fn default() -> Self {
        Store { by: HashMap::new(), bytes: 0, count: 0 }
    }
}

impl<T> Store<T> {
    /// Keeps `item` of `bytes` under `key` if the store stays at or under
    /// `limit`; gives it back otherwise.
    fn put(&mut self, key: Key, item: T, bytes: u64, now: Instant, limit: u64) -> Result<(), T> {
        if self.bytes + bytes > limit {
            return Err(item);
        }
        self.by.entry(key).or_default().push(Kept { item, bytes, at: now });
        self.bytes += bytes;
        self.count += 1;
        Ok(())
    }

    /// The item kept last under `key`, and its bytes.
    fn take(&mut self, key: &Key) -> Option<(T, u64)> {
        let kept = self.by.get_mut(key)?;
        let k = kept.pop()?;
        if kept.is_empty() {
            self.by.remove(key);
        }
        self.bytes -= k.bytes;
        self.count -= 1;
        Some((k.item, k.bytes))
    }

    /// What was kept longer than `longest`, then the oldest until the store
    /// is at or under `limit`: out of the store, to be let go by the caller.
    fn trim(&mut self, limit: u64, now: Instant, longest: Duration) -> Vec<T> {
        let mut gone = Vec::new();
        if limit == 0 {
            for (_, kept) in self.by.drain() {
                gone.extend(kept.into_iter().map(|k| k.item));
            }
            (self.bytes, self.count) = (0, 0);
            return gone;
        }
        for kept in self.by.values_mut() {
            let old = kept.iter().take_while(|k| now.saturating_duration_since(k.at) > longest).count();
            for k in kept.drain(..old) {
                self.bytes -= k.bytes;
                self.count -= 1;
                gone.push(k.item);
            }
        }
        if self.bytes > limit {
            let mut ages: Vec<(Instant, Key)> =
                self.by.iter().flat_map(|(key, kept)| kept.iter().map(|k| (k.at, *key))).collect();
            ages.sort_by_key(|&(at, _)| at);
            for (_, key) in ages {
                if self.bytes <= limit {
                    break;
                }
                let Some(kept) = self.by.get_mut(&key) else { continue };
                if kept.is_empty() {
                    continue;
                }
                let k = kept.remove(0);
                self.bytes -= k.bytes;
                self.count -= 1;
                gone.push(k.item);
            }
        }
        self.by.retain(|_, kept| !kept.is_empty());
        gone
    }
}

/// A host texture in the store.
struct Texture(ID3D12Resource);
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Texture {}

static STORE: Mutex<Option<Store<Texture>>> = Mutex::new(None);

/// The store's lock is taken with no other lock of the layer's held inside
/// it, and nothing is let go under it (a release is the driver's).
fn with_store<R>(f: impl FnOnce(&mut Store<Texture>) -> R) -> R {
    let mut g = STORE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Store::default))
}

/// Whether the card has room for kept textures ([`submission`]'s look).
static ROOM: AtomicBool = AtomicBool::new(true);

/// Taken, kept, refused (store full or no room), let go by the trim, let go
/// as something still held it; since the last line.
static COUNT: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const TAKEN: usize = 0;
const KEPT: usize = 1;
const REFUSED: usize = 2;
const TRIMMED: usize = 3;
const HELD: usize = 4;

/// The references a texture just made by `crate::texheap` has while its
/// maker holds it once (the runtime, the debug layer or the allocator may
/// hold their own); 0 until one was counted ([`fresh`]).
static BASELINE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// `texture`'s reference count now (an `AddRef` and a `Release`: the count
/// is as it was).
fn references(texture: &ID3D12Resource) -> u32 {
    use windows::core::Interface;
    let raw = texture.as_raw();
    // SAFETY: a live COM object: its first field is its method table, whose
    // first methods are `IUnknown`'s; one reference taken and given back.
    unsafe {
        let methods = *raw.cast::<*const windows::core::IUnknown_Vtbl>();
        ((*methods).AddRef)(raw);
        ((*methods).Release)(raw)
    }
}

/// A texture `crate::texheap` just made, held once by its maker: its
/// references are the baseline the store goes by ([`sole`]), counted once.
pub(crate) fn fresh(texture: &ID3D12Resource) {
    if on() && BASELINE.load(Relaxed) == 0 {
        let _ = BASELINE.compare_exchange(0, references(texture), Relaxed, Relaxed);
    }
}

/// Whether a texture with `references` is held by its giver alone, against
/// `baseline` ([`fresh`]; 0: not known, so not).
fn sole(references: u32, baseline: u32) -> bool {
    baseline != 0 && references == baseline
}

/// Bytes the store gave up in a frame for the card's room ([`submission`]):
/// the frame and the bytes.
static GIVEN_UP: Mutex<(u64, u64)> = Mutex::new((u64::MAX, 0));

/// The bytes the store gave up this frame for the card's room: free space
/// of the streamed textures' heaps once they are let go, which `crate::mips`
/// counts before it drops a kept texture of its own.
pub(crate) fn given_up() -> u64 {
    let (frame, bytes) = *GIVEN_UP.lock().unwrap_or_else(|e| e.into_inner());
    if frame == crate::frame::current() { bytes } else { 0 }
}

/// A kept texture of description `desc` and its bytes, if there is one.
pub(crate) fn take(desc: &D3D12_RESOURCE_DESC) -> Option<(ID3D12Resource, u64)> {
    if !on() {
        return None;
    }
    let at = crate::slowframe::on().then(Instant::now);
    let (Texture(texture), bytes) = with_store(|s| s.take(&Key::of(desc)))?;
    COUNT[TAKEN].fetch_add(1, Relaxed);
    if let Some(at) = at {
        crate::slowframe::made(crate::slowframe::Made::TextureReused, bytes, at.elapsed());
    }
    Some((texture, bytes))
}

/// A texture of the registry's that it let go, for `crate::host::retire`:
/// kept ([`take`]) when it is dropped, once no submission may use it,
/// if the store has room; let go otherwise.
pub(crate) struct Back {
    key: Key,
    texture: Option<ID3D12Resource>,
    bytes: u64,
}
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Back {}

impl Back {
    pub(crate) fn new(desc: &D3D12_RESOURCE_DESC, texture: ID3D12Resource, bytes: u64) -> Back {
        Back { key: Key::of(desc), texture: Some(texture), bytes }
    }
}

impl Drop for Back {
    fn drop(&mut self) {
        let Some(texture) = self.texture.take() else { return };
        // A slot that still shows it (a view's kept reference, a staged
        // one) would show the next texture's bytes: only a texture nothing
        // else holds is kept.
        if !sole(references(&texture), BASELINE.load(Relaxed)) {
            COUNT[HELD].fetch_add(1, Relaxed);
            return;
        }
        let limit = if ROOM.load(Relaxed) { cap() } else { 0 };
        let refused = with_store(|s| s.put(self.key, Texture(texture), self.bytes, Instant::now(), limit).err());
        // (Let go after the lock.)
        COUNT[if refused.is_some() { REFUSED } else { KEPT }].fetch_add(1, Relaxed);
        drop(refused);
    }
}

/// Lets `gone` go on a thread of its own, not the submitting one that
/// trimmed them: a trim may let thousands go at once, each a release of the
/// driver's. Here where that thread cannot be started.
fn let_go(gone: Vec<Texture>) {
    if gone.is_empty() {
        return;
    }
    static RELEASER: std::sync::OnceLock<Option<Mutex<std::sync::mpsc::Sender<Vec<Texture>>>>> =
        std::sync::OnceLock::new();
    let releaser = RELEASER.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::channel::<Vec<Texture>>();
        let work = move || {
            for gone in receive {
                drop(gone);
            }
        };
        match std::thread::Builder::new().name("larp-texreuse".into()).spawn(work) {
            Ok(_) => Some(Mutex::new(send)),
            Err(e) => {
                tracing::warn!("texture reuse: no thread to let kept textures go: the trim lets them go itself: {e}");
                None
            }
        }
    });
    let unsent = match releaser {
        Some(send) => send.lock().unwrap_or_else(|e| e.into_inner()).send(gone).err().map(|e| e.0),
        None => Some(gone),
    };
    drop(unsent);
}

/// Once a submission (`Host::texture_send`): the card's room is looked at
/// (once a frame: `crate::cardmem`'s figures), and the store trimmed to it;
/// what was kept too long goes. The counts are said every [`SAID_EVERY`].
pub(crate) fn submission() {
    if !on() {
        return;
    }
    static LOOKED: AtomicU64 = AtomicU64::new(u64::MAX);
    let frame = crate::frame::current();
    if LOOKED.swap(frame, Relaxed) == frame {
        return;
    }
    // What the card is asked to give up, as `crate::mips` reckons it: the use
    // with the reserve over the target, less the free space of the streamed
    // textures' heaps. The store gives that up first, before `crate::mips`
    // (called after this in the same submission) drops kept textures, which
    // are worth more.
    let (room, need) = crate::cardmem::figures().map_or((true, 0), |f| {
        let asked = f.used.saturating_add(f.reserve()).saturating_sub(f.target());
        let free = crate::texheap::bytes().map_or(0, |[heaps, taken]| heaps.saturating_sub(taken));
        (asked == 0, asked.saturating_sub(free))
    });
    ROOM.store(room, Relaxed);
    let now = Instant::now();
    let (gone, released, kept) = with_store(|s| {
        let before = s.bytes;
        let limit = if room { cap() } else { s.bytes.saturating_sub(need) };
        let gone = s.trim(limit, now, KEPT_FOR);
        (gone, before - s.bytes, (s.count, s.bytes))
    });
    if !room {
        *GIVEN_UP.lock().unwrap_or_else(|e| e.into_inner()) = (frame, released);
    }
    COUNT[TRIMMED].fetch_add(gone.len() as u64, Relaxed);
    let_go(gone);
    static SAID: Mutex<Option<Instant>> = Mutex::new(None);
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.is_none_or(|at| at.elapsed() >= SAID_EVERY) {
        *said = Some(now);
        let c: [u64; 5] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
        tracing::info!(
            "texture reuse: {} kept ({} MB, cap {} MB, room {room}); since the last line {} used again, {} kept, \
             {} let go (full or no room), {} let go held elsewhere, {} let go by the trim",
            kept.0,
            kept.1 >> 20,
            cap() >> 20,
            c[TAKEN],
            c[KEPT],
            c[REFUSED],
            c[HELD],
            c[TRIMMED]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(width: u64) -> Key {
        Key { dimension: 3, alignment: 0, width, height: 256, depth: 1, mips: 9, format: 71, samples: (1, 0), layout: 0, flags: 0 }
    }

    #[test]
    fn only_a_texture_held_by_its_giver_alone_is_kept() {
        // Baseline 1: a fresh texture's maker holds the only reference.
        assert!(sole(1, 1));
        // A slot's kept view still holds it.
        assert!(!sole(2, 1));
        // The debug layer holds one of its own on every texture.
        assert!(sole(2, 2));
        assert!(!sole(3, 2));
        // No texture counted yet: nothing is kept.
        assert!(!sole(1, 0));
    }

    #[test]
    fn the_value_is_megabytes_or_unset() {
        assert_eq!(parse_mb(None), None);
        assert_eq!(parse_mb(Some("")), None);
        assert_eq!(parse_mb(Some("x")), None);
        assert_eq!(parse_mb(Some(" 256 ")), Some(256));
        assert_eq!(parse_mb(Some("0")), Some(0));
        assert_eq!(parse_mb(Some("99999999")), Some(16 << 10));
    }

    #[test]
    fn a_texture_is_given_only_for_its_own_description() {
        let mut s = Store::default();
        let now = Instant::now();
        assert!(s.put(key(256), 1, 100, now, 1000).is_ok());
        assert_eq!(s.take(&key(512)), None);
        assert_eq!(s.take(&key(256)), Some((1, 100)));
        assert_eq!(s.take(&key(256)), None);
        assert_eq!((s.bytes, s.count), (0, 0));
        assert!(s.by.is_empty());
    }

    #[test]
    fn the_last_kept_is_given_first() {
        let mut s = Store::default();
        let now = Instant::now();
        for i in 0..3 {
            assert!(s.put(key(256), i, 10, now, 1000).is_ok());
        }
        assert_eq!(s.take(&key(256)), Some((2, 10)));
        assert_eq!((s.bytes, s.count), (20, 2));
    }

    #[test]
    fn nothing_is_kept_past_the_limit() {
        let mut s = Store::default();
        let now = Instant::now();
        assert!(s.put(key(256), 1, 600, now, 1000).is_ok());
        assert_eq!(s.put(key(256), 2, 500, now, 1000), Err(2));
        assert!(s.put(key(512), 3, 400, now, 1000).is_ok());
        assert_eq!(s.bytes, 1000);
        // No room on the card: nothing at all.
        assert_eq!(s.put(key(512), 4, 1, now, 0), Err(4));
    }

    #[test]
    fn the_trim_lets_the_stale_and_then_the_oldest_go() {
        let mut s = Store::default();
        let t0 = Instant::now();
        let t = |s: u64| t0 + Duration::from_secs(s);
        assert!(s.put(key(256), 1, 100, t(0), 10_000).is_ok());
        assert!(s.put(key(512), 2, 100, t(5), 10_000).is_ok());
        assert!(s.put(key(256), 3, 100, t(8), 10_000).is_ok());
        assert!(s.put(key(512), 4, 100, t(9), 10_000).is_ok());
        // At 12 s the one kept at 0 is past 10 s.
        let mut gone = s.trim(10_000, t(12), KEPT_FOR);
        assert_eq!(gone, vec![1]);
        assert_eq!((s.bytes, s.count), (300, 3));
        // Down to 150 bytes: the oldest go first (5 s, then 8 s).
        gone = s.trim(150, t(12), KEPT_FOR);
        gone.sort_unstable();
        assert_eq!(gone, vec![2, 3]);
        assert_eq!((s.bytes, s.count), (100, 1));
        assert_eq!(s.take(&key(512)), Some((4, 100)));
        assert!(s.by.is_empty());
    }

    #[test]
    fn no_room_lets_everything_go() {
        let mut s = Store::default();
        let now = Instant::now();
        for i in 0..4 {
            assert!(s.put(key(256 << (i % 2)), i, 10, now, 1000).is_ok());
        }
        let mut gone = s.trim(0, now, KEPT_FOR);
        gone.sort_unstable();
        assert_eq!(gone, vec![0, 1, 2, 3]);
        assert_eq!((s.bytes, s.count), (0, 0));
        assert!(s.by.is_empty());
    }

    #[test]
    fn the_key_is_every_field_of_the_description() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::*;
        let d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 9,
            Format: DXGI_FORMAT_BC1_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let base = Key::of(&d);
        assert_eq!(Key::of(&d), base);
        assert_ne!(Key::of(&D3D12_RESOURCE_DESC { MipLevels: 8, ..d }), base);
        assert_ne!(Key::of(&D3D12_RESOURCE_DESC { Format: DXGI_FORMAT_BC3_UNORM, ..d }), base);
        assert_ne!(Key::of(&D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, ..d }), base);
        assert_ne!(Key::of(&D3D12_RESOURCE_DESC { Alignment: 4096, ..d }), base);
        assert_ne!(Key::of(&D3D12_RESOURCE_DESC { DepthOrArraySize: 6, ..d }), base);
    }
}
