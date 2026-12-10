//! The card's memory as one budget for the whole layer: what the system
//! allows, what the layer aims to stay under, and what each pool may be
//! asked to give up for it.
//!
//! The system accounts a budget of the card's own memory to the process and
//! does not refuse what goes past it: it moves the excess to the PC's
//! memory, the card then reads it from there, and frames take seconds until
//! the device is removed (two release runs on a card with a budget of
//! 7.1 GB, as a Series S: 11.8 and 13.6 GB in use at the removal). Nothing
//! of the title's sizes itself by the host's card (its budgets are constants
//! by console), so the bound is the layer's to keep. `crate::hostmem` is
//! the account of what each pool holds; this module is what is done with it.
//!
//! **The figures.** The system's budget and use ([`figures`]) are asked once
//! a frame and held: every reader in a frame goes by the same figures, and
//! a copy made on a title thread costs no call into the system. The launch
//! may name a lower budget (`larp run --card-budget`, [`ask`]): for a
//! card other programs share, and for a run on a large card that is to
//! behave as a small one.
//!
//! **The target** is the budget less a margin ([`Figures::target`]): the
//! system's budget moves by hundreds of MB while a title runs, and what no
//! pool names (the runtime's and the driver's own) grows with it. The layer
//! aims to keep the use at or under the target.
//!
//! **The classes.** A pool is of one class ([`Class`]), which says what is
//! done with it when the use nears the target, in this order:
//! - a cache is dropped (the kept mip textures, `crate::mips` `Store::trim`;
//!   free space of the layer's heaps);
//! - what can be placed in the PC's memory instead is placed there
//!   ([`may_place`], asked when a copy is made);
//! - the title's own demand is left to the title, which bounds it by its
//!   stream budget: that budget stepped down while the world ran had the
//!   title retry refused loads tens of thousands of times a frame and shed
//!   slowly, so nothing here moves it; the player can ask for coarser
//!   streamed textures (the texture detail, [`ask_texture_drop`]), which the
//!   title then streams by its own level choice; and on a card whose budget
//!   is short ([`auto_drop`]) the layer takes a level off by itself while the
//!   use stays over the target and the PC's shared memory keeps growing
//!   ([`auto_step`]), and gives it back once the card has room again;
//! - the rest is required and is never refused.
//!
//! What was given up is counted in every build and said with the account's
//! line ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::hostmem::Pool;

pub(crate) mod placeline;

/// What may be done with a pool's memory when the use nears the target
/// (module comment), in the order it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Class {
    /// Held to save work, made again from what the title or the layer still
    /// has: dropped first.
    Cache = 0,
    /// On the card for speed, with a variant in the PC's memory.
    Placeable,
    /// What the title streams, bounded by its own stream budget.
    TitleDemand,
    /// What the title's frame cannot do without.
    Required,
}

/// Every class, in [`Class`]'s order, with its name in the line.
pub(crate) const CLASSES: [(Class, &str); 4] = [
    (Class::Cache, "cache"),
    (Class::Placeable, "placeable"),
    (Class::TitleDemand, "the title's streaming"),
    (Class::Required, "required"),
];

/// The class of `pool`'s memory on the card. The streamed textures are two
/// classes in one pool: the kept ones are a cache, counted apart by the
/// caller (`crate::mips::kept_bytes`).
pub(crate) fn class(pool: Pool) -> Class {
    match pool {
        Pool::Streamed | Pool::Geometry => Class::TitleDemand,
        Pool::Copies | Pool::Bind => Class::Placeable,
        Pool::Textures
        | Pool::FedHeap
        | Pool::RayTracing
        | Pool::FrameGen
        | Pool::Sharpen
        | Pool::RayReconstruction
        | Pool::Upload
        | Pool::ReadBack
        | Pool::Diagnostics
        | Pool::AliasPool => Class::Required,
    }
}

/// The budget the launch asked for, in bytes; 0: the system's.
static ASKED: AtomicU64 = AtomicU64::new(0);

/// The launch names a budget of the card's memory (`larp run
/// --card-budget`), in bytes: it takes the place of the system's where it
/// is lower. Call before the title runs.
pub fn ask(budget: Option<u64>) {
    ASKED.store(budget.unwrap_or(0), Relaxed);
    if let Some(b) = budget {
        tracing::info!("card memory: budget {} MB (--card-budget); the lower of it and the system's holds", b >> 20);
    }
}

/// The card's memory as the layer goes by it, in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Figures {
    /// The budget: the system's, or the launch's where that is lower.
    pub(crate) budget: u64,
    /// The system's own budget.
    pub(crate) system: u64,
    /// The card's own memory in use, by the system's count.
    pub(crate) used: u64,
    /// The PC's memory shared with the card in use: where the system moves
    /// what does not fit on the card, and what the card then reads over the
    /// bus ([`auto_step`]).
    pub(crate) shared: u64,
}

impl Figures {
    /// What the layer aims to stay under: the budget less a sixteenth of
    /// it, at least [`MARGIN_LEAST`].
    pub(crate) fn target(&self) -> u64 {
        self.budget.saturating_sub((self.budget / 16).max(MARGIN_LEAST))
    }

    /// The free space the streamed textures' heaps are held at while the
    /// use is near the target (`crate::mips` `Store::trim`): what the
    /// textures of the next frames take with no heap made. A sixteenth of
    /// the budget, between [`RESERVE_LEAST`] and [`RESERVE_MOST`].
    pub(crate) fn reserve(&self) -> u64 {
        (self.budget / 16).clamp(RESERVE_LEAST, RESERVE_MOST)
    }
}

/// The least margin between the budget and the target.
const MARGIN_LEAST: u64 = 256 << 20;
/// The bounds of [`Figures::reserve`].
const RESERVE_LEAST: u64 = 256 << 20;
const RESERVE_MOST: u64 = 1 << 30;

/// How long figures are held when no frame begins (a load).
const HELD: Duration = Duration::from_millis(50);

/// The looks of the auto drop's two windows ([`auto_step`]).
struct Auto {
    /// The use over the target since, and the looks counted then.
    over: Option<(Instant, u32)>,
    /// The shared memory in use when that window began.
    over_shared: u64,
    /// The use at least [`STEP_UP_ROOM`] under the target since.
    under: Option<Instant>,
}

const AUTO: Auto = Auto { over: None, over_shared: 0, under: None };

/// The last look at the system: the frame and the time of it, what it
/// gave, and the bytes of the streamed textures' heaps then.
struct Look {
    frame: u64,
    at: Option<Instant>,
    figures: Option<Figures>,
    heaps: u64,
    placed: u64,
    /// The windows of the streamed texture detail's steps ([`auto_step`]).
    auto: Auto,
}

static LOOK: Mutex<Look> = Mutex::new(Look { frame: 0, at: None, figures: None, heaps: 0, placed: 0, auto: AUTO });

/// The figures of this frame and the streamed textures' heaps' bytes at the
/// look that gave them; the system is asked at the first call of a frame
/// (and after [`HELD`] where none begins). `None`: the system reports none.
fn look() -> (Option<Figures>, u64) {
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut l);
    let out = (l.figures, l.heaps);
    drop(l);
    // Asked for outside the look's lock: the store's trim asks this module
    // for figures, and its own per-frame trim is running under its lock when
    // it does (`crate::mips` `trim_kept`).
    if TRIM_PENDING.swap(false, Relaxed) {
        crate::mips::trim_kept();
    }
    out
}

fn refresh_look(l: &mut Look) {
    let frame = crate::frame::current();
    if l.at.is_some_and(|at| l.frame == frame && at.elapsed() < HELD) {
        return;
    }
    let asked = ASKED.load(Relaxed);
    l.figures = crate::host::host().and_then(|h| h.video_memory()).map(|[system, used, _, shared]| Figures {
        budget: if asked == 0 { system } else { system.min(asked) },
        system,
        used,
        shared,
    });
    l.heaps = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps);
    l.placed = 0;
    (l.frame, l.at) = (frame, Some(Instant::now()));
    add(LOOKS, 1);
    if l.figures.is_some_and(|f| f.used > f.target()) {
        add(LOOKS_OVER, 1);
    }
    if let Some(f) = l.figures.filter(|f| auto_drop(*f))
        && let Some(down) = auto_step(&mut l.auto, f, Instant::now())
    {
        let steps = AUTO_STEPS.load(Relaxed);
        AUTO_STEPS.store(if down { steps + 1 } else { steps.saturating_sub(1) }, Relaxed);
        apply_drop();
        let mb = |b: u64| b >> 20;
        if down {
            TRIM_PENDING.store(true, Relaxed);
            tracing::info!(
                "card memory: the use stayed over the target for {} s with the PC's shared memory growing: the streamed \
                 textures step down to {steps} of at most {MOST_TEXTURE_DROP} levels below the title's choice ({} MB in \
                 use, target {} MB, {} MB shared); the kept textures are dropped for it",
                OVER_FOR.as_secs(),
                mb(f.used),
                mb(f.target()),
                mb(f.shared),
            );
        } else {
            tracing::info!(
                "card memory: the use stayed at least {} MB under the target for {} s: the streamed textures step back \
                 up to {steps} of at most {MOST_TEXTURE_DROP} levels below the title's choice ({} MB in use, target \
                 {} MB, {} MB shared)",
                mb(STEP_UP_ROOM),
                UNDER_FOR.as_secs(),
                mb(f.used),
                mb(f.target()),
                mb(f.shared),
            );
        }
    }
}

/// The card's memory as the layer goes by it this frame; `None`: the
/// system reports no figures.
pub(crate) fn figures() -> Option<Figures> {
    look().0
}

/// The texture detail the player asked for (`larp_game` `settings.rs`
/// `Target::TextureDetail`): how many levels below the title's choice every
/// streamed texture is asked for, 0 to 2. The title's own band choice is
/// replaced whole by one that takes this many bands off its answer
/// (`apps/larp` `hooks.rs` `stream_band`); the title then drops the
/// levels through its own jobs and sets its own views. Textures loaded
/// whole with their resource have no bands and keep every level.
static TEXTURE_DROP: AtomicU64 = AtomicU64::new(0);

/// Whether the title's band choice is the layer's (`stream_band` placed).
static TEXTURE_DROP_PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The player's own texture detail; the auto drop's steps are added to it.
static PLAYER_DROP: AtomicU64 = AtomicU64::new(0);

/// The steps [`auto_step`] has taken below the player's detail, 0 to
/// [`MOST_TEXTURE_DROP`].
static AUTO_STEPS: AtomicU64 = AtomicU64::new(0);

/// The player's texture detail: `levels` below the title's choice.
pub fn ask_texture_drop(levels: u32) {
    PLAYER_DROP.store(u64::from(levels.min(MOST_TEXTURE_DROP)), Relaxed);
    let levels = effective_drop();
    if TEXTURE_DROP.swap(u64::from(levels), Relaxed) != u64::from(levels) {
        tracing::info!("card memory: streamed textures {levels} levels below the title's choice");
    }
}

/// The levels below the title's choice in force: the player's with the auto
/// drop's steps, at most [`MOST_TEXTURE_DROP`] (the bands are four, and the
/// coarsest stays).
fn effective_drop() -> u32 {
    (PLAYER_DROP.load(Relaxed) + AUTO_STEPS.load(Relaxed)).min(u64::from(MOST_TEXTURE_DROP)) as u32
}

/// Puts [`effective_drop`] in force, said by the caller (a step of the auto
/// drop has a line of its own).
fn apply_drop() {
    TEXTURE_DROP.store(u64::from(effective_drop()), Relaxed);
}

/// The most levels [`ask_texture_drop`] takes: the bands are four, and the
/// coarsest stays.
const MOST_TEXTURE_DROP: u32 = 2;

/// The levels below the title's choice; read at every band the title
/// chooses.
pub fn texture_drop() -> u32 {
    TEXTURE_DROP.load(Relaxed) as u32
}

/// The title's band choice is the layer's: [`ask_texture_drop`] reaches it.
pub fn texture_drop_placed() {
    TEXTURE_DROP_PLACED.store(true, Relaxed);
}

/// The texture detail's line for the menu: empty when it takes effect.
pub fn texture_drop_status() -> String {
    if TEXTURE_DROP_PLACED.load(Relaxed) {
        String::new()
    } else {
        "not in effect: the title's band choice is not the layer's on this build".to_owned()
    }
}

/// Whether the streamed textures' heaps may grow by `bytes`: the use, with
/// what those heaps grew by since the frame's look, stays at or under the
/// target. With no figures, they may.
pub(crate) fn may_grow(bytes: u64) -> bool {
    let (Some(f), at_look) = look() else { return true };
    let grown = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps.saturating_sub(at_look));
    f.used + grown + bytes <= f.target()
}

/// Whether a copy of title memory of `bytes` may be made in the card's
/// memory instead of the PC's (`crate::shadow`): with it the use stays
/// under four fifths of the budget ([`placement_cap`]). Copies are made as
/// the world loads, before its textures and targets are on the card: the
/// fifth is theirs.
/// With no figures, it may. What was allowed since the frame's look is
/// counted with the use: a load makes many copies between two looks.
pub(crate) fn may_place(bytes: u64) -> bool {
    let mut look = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut look);
    let Some(f) = look.figures else { return true };
    if bytes > placement_room_since(f, look.placed, upscaler_on()) {
        return false;
    }
    look.placed += bytes;
    true
}

fn placement_room_since(f: Figures, placed: u64, upscaler: bool) -> u64 {
    placement_cap(f.budget, upscaler).saturating_sub(f.used.saturating_add(placed))
}

/// What the copies leave on a card under [`SHARE_UNDER`] for Ray
/// Reconstruction or frame generation, past the fifth: their own targets
/// and input copies, and what NGX and Streamline make for themselves, which
/// no pool names. An estimate, not a measurement: at a 1440p render the
/// guides are about 100 MB and frame generation's input copies 30 to 45 MB
/// a frame held, and the runtimes' own share is not reported.
const UPSCALER_ROOM: u64 = 512 << 20;

/// The use the copies placed on the card may bring the card's to: four
/// fifths of the budget, less [`UPSCALER_ROOM`] on a card under
/// [`SHARE_UNDER`] with Ray Reconstruction or frame generation on. A copy
/// past it is placed in the PC's memory, which costs reads over the bus;
/// past the budget the system pages and the device is removed.
fn placement_cap(budget: u64, upscaler: bool) -> u64 {
    let cap = budget / 10 * 8;
    if upscaler && budget < SHARE_UNDER { cap.saturating_sub(UPSCALER_ROOM) } else { cap }
}

/// Whether Ray Reconstruction or frame generation is on, so takes card
/// memory of its own ([`placement_cap`]).
fn upscaler_on() -> bool {
    crate::rr::ready() || crate::dlssfg::generated_each() > 0
}

fn placement_room() -> u64 {
    let mut look = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut look);
    look.figures.map_or(0, |f| placement_room_since(f, look.placed, upscaler_on()))
}

/// Whether the host copies of the title's alias pool share memory as the
/// title's resources share pages (`crate::poolheap`): on a card whose
/// budget is under [`SHARE_UNDER`]. Sharing saves memory and nothing else,
/// so a card with room keeps a host copy of its own for each resource.
/// `LARP_ALIAS_SHARE=1` or `0` says it for the run, whatever the card.
pub(crate) fn share_pool() -> bool {
    static ASKED: std::sync::LazyLock<Option<bool>> =
        std::sync::LazyLock::new(|| match std::env::var("LARP_ALIAS_SHARE").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        });
    // By the first figures there are, and then for the run: the budget
    // moves while the title runs, and a pool laid out is not taken apart.
    static BY_BUDGET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    ASKED.unwrap_or_else(|| match BY_BUDGET.get() {
        Some(&share) => share,
        None => figures().is_some_and(|f| *BY_BUDGET.get_or_init(|| f.budget < SHARE_UNDER)),
    })
}

/// Whether the card's budget is under [`SHARE_UNDER`] (e.g. 8 GB GPUs),
/// independent of `LARP_ALIAS_SHARE`: used to pick smaller streamed-texture
/// pool blocks to curb heap slack and WDDM paging near the VRAM budget.
pub(crate) fn tight_budget() -> bool {
    static TIGHT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    match TIGHT.get() {
        Some(&tight) => tight,
        None => figures().is_some_and(|f| *TIGHT.get_or_init(|| f.budget < SHARE_UNDER)),
    }
}

/// The budget under which the alias pool's host copies share memory
/// ([`share_pool`]): as a Series S, with a host copy each, the layer held
/// 9.4 to 9.7 GB on the card. (The system's budget is under the card's
/// size: a card of 10 GB has about 9.)
const SHARE_UNDER: u64 = 10 << 30;

/// A step of the auto drop asks for the kept textures' trim once more
/// ([`crate::mips`] `trim_kept`): asked for after the look's lock is let go,
/// since the store's trim asks this module for figures under its own.
static TRIM_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A step down needs the use over the target for at least this long, with
/// the shared memory grown by [`SHARED_GROWTH`] since the window began: the
/// card is spilling, not merely full.
const OVER_FOR: Duration = Duration::from_secs(2);
/// The looks over the target a step down needs at least: a load stalls the
/// frames, and the figures are then asked every [`HELD`], so a window of
/// time alone would count it.
const OVER_LOOKS: u32 = 8;
/// The shared memory's growth over a window that says the card is spilling:
/// the guardrail's own scale (512 MB), a sixteenth of it.
const SHARED_GROWTH: u64 = 16 << 20;
/// The use under the target, for [`UNDER_FOR`], that steps a level back up:
/// far longer than a step down takes, so a level taken for a hard load is
/// not given back at the first calm stretch.
const UNDER_FOR: Duration = Duration::from_secs(30);
/// The room the use must leave under the target for a step back up.
const STEP_UP_ROOM: u64 = 256 << 20;

/// Whether the streamed texture detail steps by itself ([`auto_step`]):
/// `LARP_VRAM_AUTO_DROP=1` or `0` says it for the run, whatever the card.
/// With neither, it is on where the card's budget is under [`SHARE_UNDER`]
/// (an 8 GB card's: the one whose excess the system moves to the PC's
/// memory) and off where the card has room. Read at the first look, when the
/// budget is first known, and said there once.
fn auto_drop(f: Figures) -> bool {
    static ASKED: std::sync::LazyLock<Option<bool>> =
        std::sync::LazyLock::new(|| match std::env::var("LARP_VRAM_AUTO_DROP").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        });
    static BY_BUDGET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static SAID: std::sync::Once = std::sync::Once::new();
    let on = ASKED.unwrap_or_else(|| *BY_BUDGET.get_or_init(|| f.budget < SHARE_UNDER));
    SAID.call_once(|| {
        tracing::info!(
            "card memory: the streamed textures {} step down by themselves while the use stays over the target and the \
             PC's shared memory keeps growing ({}; a budget of {} MB)",
            if on { "will" } else { "will not" },
            match *ASKED {
                Some(true) => "LARP_VRAM_AUTO_DROP=1",
                Some(false) => "LARP_VRAM_AUTO_DROP=0",
                None if f.budget < SHARE_UNDER => "the default under 10 GB",
                None => "the default at or over 10 GB: on only under 10 GB",
            },
            f.budget >> 20,
        );
    });
    on
}

/// One look's step of the streamed texture detail for the windows in `a`:
/// `None` with no step, `Some(true)` for a level down, `Some(false)` for one
/// back up. At most [`MOST_TEXTURE_DROP`] levels are taken, never below the
/// title's coarsest band, and a level is given back only after the use has
/// stayed [`STEP_UP_ROOM`] under the target for [`UNDER_FOR`].
fn auto_step(a: &mut Auto, f: Figures, now: Instant) -> Option<bool> {
    let target = f.target();
    let steps = AUTO_STEPS.load(Relaxed);
    if f.used > target {
        a.under = None;
        match a.over {
            None => {
                (a.over, a.over_shared) = (Some((now, 1)), f.shared);
                None
            }
            Some((since, looks)) => {
                a.over = Some((since, looks + 1));
                let grew = f.shared.saturating_sub(a.over_shared);
                if steps < u64::from(MOST_TEXTURE_DROP)
                    && looks >= OVER_LOOKS
                    && now.saturating_duration_since(since) >= OVER_FOR
                    && grew >= SHARED_GROWTH
                {
                    a.over = None;
                    return Some(true);
                }
                None
            }
        }
    } else {
        a.over = None;
        if steps == 0 || f.used.saturating_add(STEP_UP_ROOM) > target {
            a.under = None;
            return None;
        }
        match a.under {
            None => {
                a.under = Some(now);
                None
            }
            Some(since) if now.saturating_duration_since(since) >= UNDER_FOR => {
                a.under = Some(now);
                Some(false)
            }
            Some(_) => None,
        }
    }
}

// What was given up and what went past the target, since the last line.
const LOOKS: usize = 0;
const LOOKS_OVER: usize = 1;
/// Kept textures dropped for the target, and their bytes.
pub(crate) const KEPT_DROPPED: usize = 2;
pub(crate) const KEPT_DROPPED_BYTES: usize = 3;
/// Textures placed in a heap made past the target (no room in the heaps
/// there were), and textures larger than a heap, given one of their own.
pub(crate) const PAST_TARGET: usize = 4;
pub(crate) const OWN_HEAP: usize = 5;
/// Streamed textures placed; those of them placed on 4 KiB, and the bytes
/// that took less than the default alignment would have
/// (`crate::texheap`).
pub(crate) const PLACED: usize = 6;
pub(crate) const PLACED_SMALL: usize = 7;
pub(crate) const PLACED_SMALL_SAVED: usize = 8;
const COUNTS: usize = 9;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Counts `n` of `what` (one of the constants above).
pub(crate) fn add(what: usize, n: u64) {
    COUNT[what].fetch_add(n, Relaxed);
}

/// The budget's part of the account's line (`crate::hostmem` `line`), with
/// `kept` bytes of kept textures and the account `a`; the counts are since
/// the last call.
pub(crate) fn line(a: &crate::hostmem::Account, kept: u64) -> String {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
    let mb = |b: u64| b >> 20;
    let Some(f) = figures() else {
        return "; the card's budget: the system reports no figures, so nothing is bounded".to_owned();
    };
    let mut by = [0u64; CLASSES.len()];
    for (pool, bytes) in a.largest(crate::hostmem::Place::Card) {
        by[class(pool) as usize] += bytes;
    }
    // The kept textures are the streamed pool's cache; the heaps' free
    // space is nobody's.
    let kept = kept.min(by[Class::TitleDemand as usize]);
    by[Class::TitleDemand as usize] -= kept;
    by[Class::Cache as usize] += kept + a.free[crate::hostmem::Place::Card as usize];
    let named: u64 = by.iter().sum();
    by[Class::Required as usize] += f.used.saturating_sub(named);
    let classes = CLASSES.iter().map(|&(class, name)| format!("{name} {}", mb(by[class as usize]))).collect::<Vec<_>>().join(", ");
    let heaps = crate::texheap::blocks().map_or(String::new(), |[blocks, pooled, all]| {
        format!(
            "; the streamed textures' heaps: {blocks} blocks ({} MB pooled), {} MB in heaps of one texture",
            mb(pooled),
            mb(all.saturating_sub(pooled))
        )
    });
    format!(
        "; the card's budget: target {} of a budget of {}{}, the use {} it by {}; by class: {classes} (what no pool names \
         is with the required){heaps}; since the last line: {} of {} looks over the target, {} kept textures dropped for \
         it ({} MB), {} textures placed in a heap made past it, {} given a heap of their own; of {} streamed textures \
         placed {} on 4 KiB, {} MB less than at 64 KiB",
        mb(f.target()),
        mb(f.budget),
        if f.budget < f.system { " (--card-budget)" } else { "" },
        if f.used > f.target() { "over" } else { "under" },
        mb(f.used.abs_diff(f.target())),
        c[LOOKS_OVER],
        c[LOOKS],
        c[KEPT_DROPPED],
        mb(c[KEPT_DROPPED_BYTES]),
        c[PAST_TARGET],
        c[OWN_HEAP],
        c[PLACED],
        c[PLACED_SMALL],
        mb(c[PLACED_SMALL_SAVED]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    /// A Series S-like budget: what the system gives an 8 GB card.
    const EIGHT_GB_BUDGET: u64 = 71 * GIB / 10;

    #[test]
    fn an_eight_gb_card_keeps_room_for_the_upscaler_and_frame_generation() {
        let plain = placement_cap(EIGHT_GB_BUDGET, false);
        let upscaled = placement_cap(EIGHT_GB_BUDGET, true);
        assert_eq!(plain, EIGHT_GB_BUDGET / 10 * 8, "with neither on, as before");
        assert_eq!(plain - upscaled, UPSCALER_ROOM);
        let f = Figures { budget: EIGHT_GB_BUDGET, system: EIGHT_GB_BUDGET, used: 4 * GIB, shared: 0 };
        assert_eq!(placement_room_since(f, 0, true), upscaled - 4 * GIB);
        assert_eq!(placement_room_since(f, 0, false), plain - 4 * GIB);
        // A placement that fits under four fifths but eats the upscaler's room is refused.
        let f = Figures { used: upscaled, ..f };
        assert_eq!(placement_room_since(f, 0, true), 0);
        assert!(placement_room_since(f, 0, false) >= UPSCALER_ROOM);
    }

    #[test]
    fn cards_with_room_place_as_before_with_the_upscaler_on() {
        for budget in [SHARE_UNDER, 15 * GIB, 16 * GIB, 22 * GIB, 24 * GIB] {
            assert_eq!(placement_cap(budget, true), budget / 10 * 8, "budget {} MB", budget >> 20);
            assert_eq!(placement_cap(budget, false), budget / 10 * 8);
        }
    }

    #[test]
    fn the_target_is_unchanged_by_the_upscaler_room() {
        let f = Figures { budget: EIGHT_GB_BUDGET, system: EIGHT_GB_BUDGET, used: 0, shared: 0 };
        assert_eq!(f.target(), EIGHT_GB_BUDGET - EIGHT_GB_BUDGET / 16);
    }

    #[test]
    fn a_spill_over_the_target_steps_the_detail_down_and_room_steps_it_back_up() {
        AUTO_STEPS.store(0, Relaxed);
        let target = EIGHT_GB_BUDGET - EIGHT_GB_BUDGET / 16;
        let mb = 1 << 20;
        let over = Figures { budget: EIGHT_GB_BUDGET, system: EIGHT_GB_BUDGET, used: target + 64 * mb, shared: 300 * mb };
        let t0 = Instant::now();
        // Full but not spilling: no step, however long the window runs.
        let a = &mut Auto { ..AUTO };
        assert_eq!(auto_step(a, over, t0), None);
        for i in 1..=200u32 {
            assert_eq!(auto_step(a, over, t0 + Duration::from_millis(20 * u64::from(i))), None);
        }
        // The shared memory growing over the same window: a level down.
        let a = &mut Auto { ..AUTO };
        assert_eq!(auto_step(a, over, t0), None);
        let mut down = None;
        for i in 1..=200u32 {
            let f = Figures { shared: over.shared + u64::from(i) * mb, ..over };
            let now = t0 + Duration::from_millis(20 * u64::from(i));
            if let step @ Some(_) = auto_step(a, f, now) {
                down = step;
                break;
            }
        }
        assert_eq!(down, Some(true), "2 s over the target with the shared memory growing");
        AUTO_STEPS.store(1, Relaxed);
        // A step up needs the room and the longer window.
        let under = Figures { used: target - STEP_UP_ROOM - mb, ..over };
        assert_eq!(auto_step(a, under, t0), None);
        assert_eq!(auto_step(a, under, t0 + Duration::from_secs(29)), None);
        assert_eq!(auto_step(a, under, t0 + Duration::from_secs(30)), Some(false));
        // No level is taken past the title's coarsest band.
        AUTO_STEPS.store(u64::from(MOST_TEXTURE_DROP), Relaxed);
        assert_eq!(effective_drop(), MOST_TEXTURE_DROP);
        AUTO_STEPS.store(0, Relaxed);
    }
}
