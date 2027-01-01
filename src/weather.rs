//! Dynamic weather progression and Story Seasons fixes for GTA VI 1.0.2.1 (`0x6AF783D4`) on `cnf`.
//!
//! Adapted for `cnf` + `cnf-loader` from `sov87/larp-weather-fix` and `viper-mods/mod-weather-fix`
//! (GPL-3.0-or-later). Leaves `handoff_to_dynamic` (`0x2370C10`), `eval_offset_hours` (`0x2370E40`),
//! `update_overtime` (`0x2371B40`), and `update_dynamic+0x150` (`0x23710A0`) to `cnf.exe`'s own
//! built-in hooks, while installing all remaining fixes.
//!
//! v0.1.1 improvements:
//! - Trainer-aware lock provenance: distinguishes weather locks left behind by missions or loaded
//!   from bugged saves vs. weather manually set in free roam via a trainer (e.g. ViceMenu), so
//!   autosaves and free-roam timers no longer override trainer-chosen weather.
//! - Smooth overtime blend (default 25s) into live scheduled dynamic weather when releasing an
//!   orphaned mission/save-loaded lock, avoiding abrupt sky snaps.
//! - Configurable `cnf_weather_fix.ini` next to `cnf_weather_fix.dll`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::detour::{PreparedDetour, TrampolineArena, patch_bytes, prepare_detour};
use crate::log_line;

const EXPECTED_PE_TIMESTAMP: u32 = 0x6AF7_83D4;

const MAX_WEATHER_TYPES: usize = 256;
const MAX_SUBSEASONS: usize = 8;

const CLOCK_RUNNING_WINDOW: Duration = Duration::from_secs(5);

// Function RVAs (not hooked by cnf.exe)
const RVA_OVERTIME_PERSIST_PATCH: usize = 0x3E9_5141;
const RVA_CLEAR_WEATHER_PERSIST: usize = 0x3EB_8510;
const RVA_RESET_WEATHER_OVERRIDES: usize = 0x3E8_FC40;
const RVA_FIND_WEATHER_IN_SEASON: usize = 0x237_0A60;
const RVA_GET_PREV_DAY_PATTERN: usize = 0x237_0F00;
const RVA_UPDATE_DYNAMIC: usize = 0x237_0F50;
const RVA_WEATHER_CLOCK_LOAD: usize = 0x288_0D50;

// Helper call RVAs
const CALL_LOCK_MUTEX: usize = 0x000_4B40;
const CALL_UNLOCK_MUTEX: usize = 0x4D9_DAB0;
const CALL_CONDITION_IS_ACTIVE: usize = 0x00F_CE80;
const CALL_EVAL_DYNAMIC_AT_DATE: usize = 0x158_12E0;
const CALL_SET_WEATHER_CYCLE_SEASON: usize = 0x237_0890;
const CALL_CLEAR_FORCED_WEATHER: usize = 0x237_0E70;
const CALL_START_OVERTIME_WEATHER: usize = 0x237_0EB0;
const CALL_ADD_SECONDS: usize = 0x51A_CFB0;
const CALL_ADD_DAYS: usize = 0x51A_D0A0;
const CALL_EPOCH_SECONDS: usize = 0x535_1DC0;
const CALL_DAYS_SINCE_YEAR: usize = 0x535_1DF0;

// Global RVAs
const GLOB_STORY_COND_SLOTS: usize = 0x9DF_7A28;
const GLOB_STORY_COND_TABLE_PTR: usize = 0x9DF_7A30;
const GLOB_SCRIPT_MUTEX: usize = 0xAAD_44E0;
const GLOB_ATMOS_PRESET_MGR_PTR: usize = 0x856_E340;
const GLOB_ON_MISSION_FLAG: usize = 0x9E4_0E38;
const GLOB_CLOCK_PAUSED_FLAG: usize = 0x7F0_28B3;
const GLOB_CLOCK: usize = 0xAB5_CDC0;
const GLOB_DAY_OFFSET: usize = 0xAB4_6140;
const GLOB_TIME_OFFSET: usize = 0xAB4_6144;
const GLOB_OVER_TYPE_IDX: usize = 0xAB4_61B0;
const GLOB_PERSIST_AFTER_OVER: usize = 0xAB4_61C5;
const GLOB_RELEASE_PENDING: usize = 0xAB4_61C6;
const GLOB_HOLD_UNTIL_EPOCH_SEC: usize = 0xAB4_61C8;
const GLOB_FORCE_TYPE_IDX: usize = 0xAB4_61CC;
const GLOB_FREEZE_WEATHER: usize = 0xAB4_61D0;
const GLOB_SCRIPT_TRANS_PREV: usize = 0xAB4_61E8;
const GLOB_SCRIPT_TRANS_NEXT: usize = 0xAB4_61EC;
const GLOB_OVERRIDE_TYPE_IDX: usize = 0xAB4_6418;
const GLOB_DAY_PATTERNS_PTR: usize = 0xAB4_6528;
const GLOB_DAY_PATTERNS_COUNT: usize = 0xAB4_6530;
const GLOB_WEATHER_SETS_PTR: usize = 0xAB4_6538;
const GLOB_WEATHER_SET_COUNT: usize = 0xAB4_6540;
const GLOB_ACTIVE_CYCLE_IDX: usize = 0xAB4_6548;
const GLOB_ACTIVE_SEASON_IDX: usize = 0xAB4_654C;

/// Story progression stages (latest first): `(story_flag_hash, season_set_idx, subseason_idx, chapter_num)`.
const STORY_STAGES: [(u32, u32, u32, u8); 5] = [
    (0x9817_5B29, 3, 0, 5), // Chapter 5 -> Autumn 1
    (0x47B0_3A5C, 2, 0, 4), // Chapter 4 -> Summer 1
    (0x35C1_167E, 1, 1, 3), // Chapter 3 -> Spring 2
    (0x63F7_F2EB, 1, 0, 2), // Chapter 2 -> Spring 1
    (0x0161_2DBB, 0, 1, 1), // Chapter 1 -> Winter 2
];

fn subseason_label(ci: u32, si: u32) -> &'static str {
    match (ci, si) {
        (0, 0) => "Winter 1 (Prologue/Start)",
        (0, 1) => "Winter 2 (Chapter 1)",
        (1, 0) => "Spring 1 (Chapter 2)",
        (1, 1) => "Spring 2 (Chapter 3)",
        (2, 0) => "Summer 1 (Chapter 4)",
        (2, 1) => "Summer 2",
        (3, 0) => "Autumn 1 (Chapter 5)",
        (3, 1) => "Autumn 2",
        _ => "Custom/Other",
    }
}

// ---------------------------------------------------------------------------
// Configuration (`cnf_weather_fix.ini`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub story_seasons: bool,
    pub watchdog: bool,
    pub post_mission_grace_sec: f32,
    pub post_load_grace_sec: f32,
    /// `0.0` (default) = never override weather manually set in free roam (e.g. via ViceMenu).
    pub freeroam_manual_timeout_sec: f32,
    /// Smooth overtime blend duration (seconds) when releasing an orphaned lock (`0.0` = instant).
    pub smooth_release_sec: f32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            story_seasons: true,
            watchdog: true,
            post_mission_grace_sec: 15.0,
            post_load_grace_sec: 30.0,
            freeroam_manual_timeout_sec: 0.0,
            smooth_release_sec: 25.0,
        }
    }
}

const DEFAULT_INI: &str = "\
; cnf-weather-fix configuration
[weather]
; Automatically advance seasons (Winter -> Spring -> Summer -> Autumn) with Story Chapters 1-5
story_seasons = 1

; Release orphaned weather locks left behind after missions or loaded from previously bugged saves
watchdog = 1
post_mission_grace_sec = 15
post_load_grace_sec = 30

; Timeout in seconds for weather locks set manually in free roam (e.g. via ViceMenu / trainer).
; 0 = keep manual trainer weather indefinitely until you clear it or start a mission.
freeroam_manual_timeout_sec = 0

; Smooth transition duration (in real seconds) when releasing an orphaned lock back to dynamic weather
smooth_release_sec = 25
";

static CONFIG: OnceLock<Config> = OnceLock::new();

fn cfg() -> Config {
    *CONFIG.get_or_init(Config::default)
}

fn parse_ini(text: &str) -> Config {
    let mut c = Config::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.split([';', '#']).next().unwrap_or("").trim().to_ascii_lowercase();
        let parse_bool = |s: &str| matches!(s, "1" | "true" | "on" | "yes");
        match key.as_str() {
            "story_seasons" => c.story_seasons = parse_bool(&val),
            "watchdog" => c.watchdog = parse_bool(&val),
            "post_mission_grace_sec" => {
                if let Ok(n) = val.parse::<f32>() && n >= 1.0 {
                    c.post_mission_grace_sec = n;
                }
            }
            "post_load_grace_sec" => {
                if let Ok(n) = val.parse::<f32>() && n >= 1.0 {
                    c.post_load_grace_sec = n;
                }
            }
            "freeroam_manual_timeout_sec" => {
                if let Ok(n) = val.parse::<f32>() && n >= 0.0 {
                    c.freeroam_manual_timeout_sec = n;
                }
            }
            "smooth_release_sec" => {
                if let Ok(n) = val.parse::<f32>() && n >= 0.0 {
                    c.smooth_release_sec = n;
                }
            }
            _ => {}
        }
    }
    c
}

pub fn load_or_create_ini(path: &Path) {
    let c = match std::fs::read_to_string(path) {
        Ok(txt) => parse_ini(&txt),
        Err(_) => {
            let _ = std::fs::write(path, DEFAULT_INI);
            Config::default()
        }
    };
    let _ = CONFIG.set(c);
}

// ---------------------------------------------------------------------------
// Lock provenance state machine
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockOrigin {
    None,
    /// Lock was active during a mission or atmosphere preset and lingered after it ended.
    MissionOrPreset,
    /// Lock was already baked into a save file at `weather_clock_load` time.
    SaveLoad,
    /// Lock was newly applied while already in free roam (e.g. player used a trainer).
    ManualFreeRoam,
}

#[derive(Debug)]
struct WatchdogState {
    last_story_rank: i32,
    just_loaded_save: bool,
    last_clock_sec_key: i32,
    last_clock_adv_at: Option<Instant>,
    last_tick_at: Option<Instant>,
    lock_origin: LockOrigin,
    lock_accum_sec: f32,
    tracked_lock_type: i32,
    tracked_frozen: u8,
    logged_manual_skip: bool,
}

impl Default for WatchdogState {
    fn default() -> Self {
        Self {
            last_story_rank: -2,
            just_loaded_save: false,
            last_clock_sec_key: -1,
            last_clock_adv_at: None,
            last_tick_at: None,
            lock_origin: LockOrigin::None,
            lock_accum_sec: 0.0,
            tracked_lock_type: -2,
            tracked_frozen: 0,
            logged_manual_skip: false,
        }
    }
}

impl WatchdogState {
    fn on_save_loaded(&mut self) {
        self.just_loaded_save = true;
        self.lock_origin = LockOrigin::None;
        self.lock_accum_sec = 0.0;
        self.tracked_lock_type = -2;
        self.tracked_frozen = 0;
        self.logged_manual_skip = false;
    }

    /// Evaluates one tick of lock provenance and returns `Some(reason)` if the lock should be released.
    fn step_lock(
        &mut self,
        c: &Config,
        in_mission_or_preset: bool,
        has_lock: bool,
        release_in_flight: bool,
        script_trans_active: bool,
        force_type: i32,
        frozen: u8,
        clock_running: bool,
        elapsed_sec: f32,
    ) -> (Option<&'static str>, bool) {
        if !c.watchdog || !has_lock {
            self.just_loaded_save = false;
            self.lock_origin = LockOrigin::None;
            self.lock_accum_sec = 0.0;
            self.tracked_lock_type = -2;
            self.tracked_frozen = 0;
            self.logged_manual_skip = false;
            return (None, false);
        }

        if in_mission_or_preset {
            self.just_loaded_save = false;
            self.lock_origin = LockOrigin::MissionOrPreset;
            self.lock_accum_sec = 0.0;
            self.tracked_lock_type = force_type;
            self.tracked_frozen = frozen;
            self.logged_manual_skip = false;
            return (None, false);
        }

        // We are in free roam with `has_lock == true`.
        let lock_changed = force_type != self.tracked_lock_type || frozen != self.tracked_frozen;
        if self.just_loaded_save {
            self.just_loaded_save = false;
            self.lock_origin = LockOrigin::SaveLoad;
            self.lock_accum_sec = 0.0;
            self.tracked_lock_type = force_type;
            self.tracked_frozen = frozen;
            self.logged_manual_skip = false;
        } else if self.lock_origin == LockOrigin::None || lock_changed {
            // A brand-new lock (or changed weather ID) appeared while already in free roam -> trainer / manual!
            self.lock_origin = LockOrigin::ManualFreeRoam;
            self.lock_accum_sec = 0.0;
            self.tracked_lock_type = force_type;
            self.tracked_frozen = frozen;
            self.logged_manual_skip = false;
        }

        if release_in_flight || script_trans_active {
            self.lock_accum_sec = 0.0;
            return (None, false);
        }

        let (target_sec, reason) = match self.lock_origin {
            LockOrigin::MissionOrPreset => (c.post_mission_grace_sec, "post-mission orphaned lock"),
            LockOrigin::SaveLoad => (c.post_load_grace_sec, "save-loaded stuck lock"),
            LockOrigin::ManualFreeRoam => {
                if c.freeroam_manual_timeout_sec <= 0.0 {
                    let log_now = !self.logged_manual_skip;
                    self.logged_manual_skip = true;
                    return (None, log_now);
                }
                (c.freeroam_manual_timeout_sec, "manual free-roam timeout")
            }
            LockOrigin::None => return (None, false),
        };

        if clock_running {
            self.lock_accum_sec += elapsed_sec;
            if self.lock_accum_sec >= target_sec {
                self.lock_origin = LockOrigin::None;
                self.lock_accum_sec = 0.0;
                self.tracked_lock_type = -2;
                self.tracked_frozen = 0;
                self.logged_manual_skip = false;
                return (Some(reason), false);
            }
        }
        (None, false)
    }
}

static BASE_ADDR: AtomicUsize = AtomicUsize::new(0);
static ARENA: OnceLock<Mutex<TrampolineArena>> = OnceLock::new();

static ORIG_CLEAR_WEATHER_PERSIST: AtomicUsize = AtomicUsize::new(0);
static ORIG_RESET_WEATHER_OVERRIDES: AtomicUsize = AtomicUsize::new(0);
static ORIG_FIND_WEATHER_IN_SEASON: AtomicUsize = AtomicUsize::new(0);
static ORIG_GET_PREV_DAY_PATTERN: AtomicUsize = AtomicUsize::new(0);
static ORIG_UPDATE_DYNAMIC: AtomicUsize = AtomicUsize::new(0);
static ORIG_WEATHER_CLOCK_LOAD: AtomicUsize = AtomicUsize::new(0);

static DAY0_WRAPS_FIXED: AtomicU32 = AtomicU32::new(0);
static LOGGED_TABLES_READY: AtomicBool = AtomicBool::new(false);
static PENDING_SEASON_SYNC: AtomicBool = AtomicBool::new(true);

struct RuntimeSeasonMap {
    b_to_a: [i16; MAX_WEATHER_TYPES],
    a_to_b: [[i16; MAX_SUBSEASONS]; MAX_WEATHER_TYPES],
}

static SEASON_MAP: OnceLock<RuntimeSeasonMap> = OnceLock::new();
static WATCHDOG: OnceLock<Mutex<WatchdogState>> = OnceLock::new();

fn watchdog() -> &'static Mutex<WatchdogState> {
    WATCHDOG.get_or_init(|| Mutex::new(WatchdogState::default()))
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DateTime {
    weekday: i32,
    day: i32,
    month: i32,
    year: i32,
    hour: i32,
    minute: i32,
    second: i32,
    ms: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SeasonDayState {
    cycle_idx: u32,
    season_idx: u32,
    day_idx: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WeatherEvalOut {
    prev_type: u32,
    next_type: u32,
    interp: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CycleEntry {
    hash: u32,
    day_of_year: i32,
    days: *const u32,
    count: u16,
    capacity: u16,
    _pad: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SetEntry {
    hash: u32,
    _pad0: u32,
    cycles: *const CycleEntry,
    count: u16,
    capacity: u16,
    _pad1: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DayPattern {
    _header: [u8; 16],
    arr_a: *const u32,
    count_a: u16,
    _cap_a: u16,
    _pad_a: u32,
    arr_b: *const u32,
    count_b: u16,
    _cap_b: u16,
    _pad_b: u32,
    cum_times: *const f32,
    count_t: u16,
    _cap_t: u16,
    _pad_t: u32,
    _tail: [u8; 16],
}

const _: () = assert!(std::mem::size_of::<DateTime>() == 32);
const _: () = assert!(std::mem::size_of::<CycleEntry>() == 40);
const _: () = assert!(std::mem::size_of::<SetEntry>() == 24);
const _: () = assert!(std::mem::size_of::<DayPattern>() == 80);

#[inline]
fn base() -> usize {
    BASE_ADDR.load(Ordering::Acquire)
}

#[inline]
unsafe fn get<T: Copy>(addr: usize) -> T {
    unsafe { (addr as *const T).read_unaligned() }
}

#[inline]
unsafe fn put<T>(addr: usize, value: T) {
    unsafe { (addr as *mut T).write_unaligned(value) }
}

unsafe fn lock_mutex(b: usize) {
    let f: extern "system" fn(usize) = unsafe { std::mem::transmute(b + CALL_LOCK_MUTEX) };
    f(b + GLOB_SCRIPT_MUTEX);
}

unsafe fn unlock_mutex(b: usize) {
    let f: extern "system" fn(usize) = unsafe { std::mem::transmute(b + CALL_UNLOCK_MUTEX) };
    f(b + GLOB_SCRIPT_MUTEX);
}

unsafe fn condition_is_active(b: usize, hash: u32) -> bool {
    let f: extern "system" fn(u32) -> u8 = unsafe { std::mem::transmute(b + CALL_CONDITION_IS_ACTIVE) };
    f(hash) != 0
}

unsafe fn eval_dynamic_at_date(b: usize, dt: *mut DateTime, sd: *mut SeasonDayState, out: *mut WeatherEvalOut) {
    let f: extern "system" fn(*mut DateTime, *mut SeasonDayState, *mut WeatherEvalOut) -> u64 =
        unsafe { std::mem::transmute(b + CALL_EVAL_DYNAMIC_AT_DATE) };
    f(dt, sd, out);
}

unsafe fn set_weather_cycle_season(b: usize, season_set_hash: u32, cycle_hash: u32) {
    let f: extern "system" fn(u32, u32) = unsafe { std::mem::transmute(b + CALL_SET_WEATHER_CYCLE_SEASON) };
    f(season_set_hash, cycle_hash);
}

unsafe fn clear_forced_weather(b: usize) {
    let f: extern "system" fn() -> u64 = unsafe { std::mem::transmute(b + CALL_CLEAR_FORCED_WEATHER) };
    f();
}

unsafe fn start_overtime_weather(b: usize, type_idx: u32, dur_sec: f32, persist_after: u8) {
    let f: extern "system" fn(u32, f32, u8) = unsafe { std::mem::transmute(b + CALL_START_OVERTIME_WEATHER) };
    f(type_idx, dur_sec, persist_after);
}

unsafe fn add_seconds(b: usize, dt: *mut DateTime, seconds: i32) {
    let f: extern "system" fn(*mut DateTime, i32) -> u64 = unsafe { std::mem::transmute(b + CALL_ADD_SECONDS) };
    f(dt, seconds);
}

unsafe fn add_days(b: usize, dt: *mut DateTime, days: i32) {
    let f: extern "system" fn(*mut DateTime, i32) -> u64 = unsafe { std::mem::transmute(b + CALL_ADD_DAYS) };
    f(dt, days);
}

unsafe fn epoch_seconds(b: usize, dt: *const DateTime, epoch_year: u32) -> i32 {
    let f: extern "system" fn(*const DateTime, u32) -> i32 = unsafe { std::mem::transmute(b + CALL_EPOCH_SECONDS) };
    f(dt, epoch_year)
}

unsafe fn days_since_year(b: usize, dt: *const DateTime, epoch_year: u32) -> i32 {
    let f: extern "system" fn(*const DateTime, u32) -> i32 = unsafe { std::mem::transmute(b + CALL_DAYS_SINCE_YEAR) };
    f(dt, epoch_year)
}

fn time_of_day_fraction(dt: &DateTime) -> f32 {
    let h = dt.hour as f32
        + (dt.minute as f32) / 60.0
        + (dt.second as f32) / 3600.0
        + (dt.ms as f32) / 3_600_000.0;
    h / 24.0
}

fn clock_is_valid(c: &DateTime) -> bool {
    (1970..2600).contains(&c.year)
        && (0..12).contains(&c.month)
        && (1..=31).contains(&c.day)
        && (0..24).contains(&c.hour)
        && (0..60).contains(&c.minute)
        && (0..60).contains(&c.second)
}

unsafe fn weather_tables_ready(b: usize) -> bool {
    let set_count = unsafe { get::<u16>(b + GLOB_WEATHER_SET_COUNT) };
    let pat_count = unsafe { get::<u16>(b + GLOB_DAY_PATTERNS_COUNT) };
    let sets = unsafe { get::<*const SetEntry>(b + GLOB_WEATHER_SETS_PTR) };
    let pats = unsafe { get::<*const DayPattern>(b + GLOB_DAY_PATTERNS_PTR) };
    if set_count < 4 || pat_count == 0 || sets.is_null() || pats.is_null() {
        return false;
    }
    let ci = unsafe { get::<u32>(b + GLOB_ACTIVE_CYCLE_IDX) };
    let si = unsafe { get::<u32>(b + GLOB_ACTIVE_SEASON_IDX) };
    if ci >= u32::from(set_count) {
        return false;
    }
    let set = unsafe { *sets.add(ci as usize) };
    if set.cycles.is_null() || si >= u32::from(set.count) {
        return false;
    }
    let cyc = unsafe { *set.cycles.add(si as usize) };
    !cyc.days.is_null() && cyc.count > 0
}

unsafe fn get_active_preset_count(b: usize) -> u32 {
    let mgr = unsafe { get::<usize>(b + GLOB_ATMOS_PRESET_MGR_PTR) };
    if mgr == 0 {
        return 0;
    }
    unsafe { get::<u32>(mgr + 4) }
}

unsafe fn ensure_season_map(b: usize) -> &'static RuntimeSeasonMap {
    SEASON_MAP.get_or_init(|| {
        let mut map = RuntimeSeasonMap {
            b_to_a: [-1; MAX_WEATHER_TYPES],
            a_to_b: [[-1; MAX_SUBSEASONS]; MAX_WEATHER_TYPES],
        };
        let set_count = unsafe { get::<u16>(b + GLOB_WEATHER_SET_COUNT) }.min(4);
        let pat_count = usize::from(unsafe { get::<u16>(b + GLOB_DAY_PATTERNS_COUNT) });
        let sets = unsafe { get::<*const SetEntry>(b + GLOB_WEATHER_SETS_PTR) };
        let pats = unsafe { get::<*const DayPattern>(b + GLOB_DAY_PATTERNS_PTR) };
        if sets.is_null() || pats.is_null() || pat_count == 0 {
            return map;
        }
        for ci in 0..usize::from(set_count) {
            let set = unsafe { *sets.add(ci) };
            if set.cycles.is_null() {
                continue;
            }
            let sub_count = usize::from(set.count).min(2);
            for si in 0..sub_count {
                let rank = ci * 2 + si;
                if rank >= MAX_SUBSEASONS {
                    continue;
                }
                let cyc = unsafe { *set.cycles.add(si) };
                if cyc.days.is_null() {
                    continue;
                }
                for d in 0..usize::from(cyc.count) {
                    let pat_idx = unsafe { *cyc.days.add(d) } as usize;
                    if pat_idx >= pat_count {
                        continue;
                    }
                    let pat = unsafe { *pats.add(pat_idx) };
                    if pat.arr_a.is_null() || pat.arr_b.is_null() {
                        continue;
                    }
                    let n = usize::from(pat.count_a.min(pat.count_b));
                    for j in 0..n {
                        let a = unsafe { *pat.arr_a.add(j) } as usize;
                        let sb = unsafe { *pat.arr_b.add(j) } as usize;
                        if a < MAX_WEATHER_TYPES && sb < MAX_WEATHER_TYPES {
                            if map.b_to_a[sb] < 0 {
                                map.b_to_a[sb] = a as i16;
                            }
                            if map.a_to_b[a][rank] < 0 {
                                map.a_to_b[a][rank] = sb as i16;
                            }
                        }
                    }
                }
            }
        }
        map
    })
}

unsafe fn find_in_season_array_a(b: usize, type_idx: i32, out_day_off: *mut i32, out_time_off: *mut f32) -> bool {
    if type_idx < 0 || out_day_off.is_null() || out_time_off.is_null() || !unsafe { weather_tables_ready(b) } {
        return false;
    }
    let ci = unsafe { get::<u32>(b + GLOB_ACTIVE_CYCLE_IDX) } as usize;
    let si = unsafe { get::<u32>(b + GLOB_ACTIVE_SEASON_IDX) } as usize;
    let sets = unsafe { get::<*const SetEntry>(b + GLOB_WEATHER_SETS_PTR) };
    let pats = unsafe { get::<*const DayPattern>(b + GLOB_DAY_PATTERNS_PTR) };
    let pat_count = usize::from(unsafe { get::<u16>(b + GLOB_DAY_PATTERNS_COUNT) });
    let cyc = unsafe { *(*sets.add(ci)).cycles.add(si) };
    let num_days = u32::from(cyc.count);
    if num_days == 0 {
        return false;
    }
    let clk = unsafe { get::<DateTime>(b + GLOB_CLOCK) };
    if !clock_is_valid(&clk) {
        return false;
    }
    let raw_days = unsafe { days_since_year(b, &clk, 1970) }.max(0);
    let base_idx = (raw_days as u32) % num_days;
    let cur_frac = time_of_day_fraction(&clk);

    for d in 0..num_days {
        let idx = ((base_idx + d) % num_days) as usize;
        let pat_idx = unsafe { *cyc.days.add(idx) } as usize;
        if pat_idx >= pat_count {
            continue;
        }
        let pat = unsafe { *pats.add(pat_idx) };
        if pat.arr_a.is_null() || pat.cum_times.is_null() || pat.count_a == 0 || pat.count_t < pat.count_a {
            continue;
        }
        let mut found = false;
        let mut best_time = 0.0f32;
        let mut best_dist = 2.0f32;
        for j in 0..usize::from(pat.count_a) {
            if unsafe { *pat.arr_a.add(j) } as i32 == type_idx {
                let frac = unsafe { *pat.cum_times.add(j) };
                let dist = (frac - cur_frac).abs();
                if dist < best_dist {
                    best_dist = dist;
                    best_time = frac;
                    found = true;
                }
            }
        }
        if found {
            let mut diff = best_time - cur_frac;
            if diff.abs() < 0.01 {
                diff = 0.0;
            }
            unsafe {
                *out_day_off = d as i32;
                *out_time_off = diff;
            }
            return true;
        }
    }
    false
}

unsafe fn query_story_stage(b: usize) -> (i32, u8) {
    let slots = unsafe { get::<u32>(b + GLOB_STORY_COND_SLOTS) };
    let table = unsafe { get::<usize>(b + GLOB_STORY_COND_TABLE_PTR) };
    if slots == 0 || table == 0 {
        return (0, 0);
    }
    for &(cond_hash, ci, si, ch_num) in &STORY_STAGES {
        if unsafe { condition_is_active(b, cond_hash) } {
            return ((ci * 2 + si) as i32, ch_num);
        }
    }
    (0, 0)
}

// ---------------------------------------------------------------------------
// Detour callbacks
// ---------------------------------------------------------------------------

extern "system" fn hook_find_weather_in_season(type_idx: i32, out_day_off: *mut i32, out_time_off: *mut f32) -> u8 {
    let orig: extern "system" fn(i32, *mut i32, *mut f32) -> u8 =
        unsafe { std::mem::transmute(ORIG_FIND_WEATHER_IN_SEASON.load(Ordering::Acquire)) };
    let initial_ok = orig(type_idx, out_day_off, out_time_off);

    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        let mut ok = initial_ok;
        let b = base();
        if ok == 0 && weather_tables_ready(b) {
            let ci = get::<u32>(b + GLOB_ACTIVE_CYCLE_IDX) as usize;
            let si = get::<u32>(b + GLOB_ACTIVE_SEASON_IDX) as usize;
            let rank = ci * 2 + si;

            if find_in_season_array_a(b, type_idx, out_day_off, out_time_off) {
                ok = 1;
            }
            if ok == 0 && type_idx >= 0 && (type_idx as usize) < MAX_WEATHER_TYPES && rank < MAX_SUBSEASONS {
                let map = ensure_season_map(b);
                let mut candidate = i32::from(map.a_to_b[type_idx as usize][rank]);
                if candidate < 0 {
                    let canon = map.b_to_a[type_idx as usize];
                    if canon >= 0 && (canon as usize) < MAX_WEATHER_TYPES {
                        candidate = i32::from(map.a_to_b[canon as usize][rank]);
                        if candidate < 0 && find_in_season_array_a(b, i32::from(canon), out_day_off, out_time_off) {
                            ok = 1;
                        }
                    }
                }
                if ok == 0 && candidate >= 0 && candidate != type_idx {
                    ok = orig(candidate, out_day_off, out_time_off);
                }
            }
        }

        if ok != 0 && !out_day_off.is_null() && !out_time_off.is_null() && weather_tables_ready(b) {
            let ci = get::<u32>(b + GLOB_ACTIVE_CYCLE_IDX) as usize;
            let si = get::<u32>(b + GLOB_ACTIVE_SEASON_IDX) as usize;
            let sets = get::<*const SetEntry>(b + GLOB_WEATHER_SETS_PTR);
            let num_days = i32::from((*(*sets.add(ci)).cycles.add(si)).count);
            if num_days > 0 {
                let mut day_off = *out_day_off;
                while day_off < 0 {
                    day_off += num_days;
                }
                let clk = get::<DateTime>(b + GLOB_CLOCK);
                let raw_days = days_since_year(b, &clk, 1970);
                if raw_days + day_off <= 0 && *out_time_off < 0.0 {
                    day_off += num_days;
                }
                *out_day_off = day_off;
            }
        }
        ok
    }))
    .unwrap_or(initial_ok)
}

extern "system" fn hook_clear_weather_persist() {
    let _ = std::panic::catch_unwind(|| unsafe {
        let b = base();
        let force = get::<i32>(b + GLOB_FORCE_TYPE_IDX);
        let over = get::<i32>(b + GLOB_OVER_TYPE_IDX);
        let pers_after = get::<u8>(b + GLOB_PERSIST_AFTER_OVER);
        if force < 0 && over != -1 && pers_after == 1 {
            put::<u8>(b + GLOB_PERSIST_AFTER_OVER, 0);
            log_line(&format!("Fix 2c: cleared mid-overtime persist flag for weather type #{over}"));
        }
    });
    let orig: extern "system" fn() =
        unsafe { std::mem::transmute(ORIG_CLEAR_WEATHER_PERSIST.load(Ordering::Acquire)) };
    orig();
}

extern "system" fn hook_reset_weather_overrides(ctx: usize) -> i64 {
    let orig: extern "system" fn(usize) -> i64 =
        unsafe { std::mem::transmute(ORIG_RESET_WEATHER_OVERRIDES.load(Ordering::Acquire)) };
    let ret = orig(ctx);
    if ctx == 0 {
        return ret;
    }
    let _ = std::panic::catch_unwind(|| unsafe {
        let arg_count = get::<i32>(ctx + 16);
        if arg_count < 0 {
            return;
        }
        let b = base();
        lock_mutex(b);
        let force = get::<i32>(b + GLOB_FORCE_TYPE_IDX);
        let over = get::<i32>(b + GLOB_OVER_TYPE_IDX);
        let freeze = get::<u8>(b + GLOB_FREEZE_WEATHER);
        let pers_after = get::<u8>(b + GLOB_PERSIST_AFTER_OVER);
        if force >= 0 || freeze != 0 || (over != -1 && pers_after == 1) {
            put::<u8>(b + GLOB_FREEZE_WEATHER, 0);
            if over != -1 && pers_after == 1 {
                put::<u8>(b + GLOB_PERSIST_AFTER_OVER, 0);
            }
            hook_clear_weather_persist();
            if get::<i32>(b + GLOB_FORCE_TYPE_IDX) >= 0 && get::<i32>(b + GLOB_OVER_TYPE_IDX) == -1 {
                clear_forced_weather(b);
            }
            log_line("Fix 5: _RESET_WEATHER_OVERRIDES cleared residual weather lock/freeze");
        }
        unlock_mutex(b);
    });
    ret
}

extern "system" fn hook_get_prev_day_pattern(state: *const SeasonDayState) -> usize {
    let orig: extern "system" fn(*const SeasonDayState) -> usize =
        unsafe { std::mem::transmute(ORIG_GET_PREV_DAY_PATTERN.load(Ordering::Acquire)) };
    if state.is_null() {
        return orig(state);
    }
    std::panic::catch_unwind(|| unsafe {
        let b = base();
        if !weather_tables_ready(b) {
            return orig(state);
        }
        let s = *state;
        let set_count = get::<u16>(b + GLOB_WEATHER_SET_COUNT);
        if s.cycle_idx >= u32::from(set_count) {
            return orig(state);
        }
        let sets = get::<*const SetEntry>(b + GLOB_WEATHER_SETS_PTR);
        let set = *sets.add(s.cycle_idx as usize);
        if set.cycles.is_null() || s.season_idx >= u32::from(set.count) {
            return orig(state);
        }
        let cyc = *set.cycles.add(s.season_idx as usize);
        let num_days = u32::from(cyc.count);
        if cyc.days.is_null() || num_days == 0 {
            return orig(state);
        }
        if s.day_idx == 0 {
            let n = DAY0_WRAPS_FIXED.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n == 16 || n == 256 {
                log_line(&format!("Fix 4: prevented day-0 previous-day unsigned wraparound ({n}x)"));
            }
        }
        let prev_idx = (s.day_idx + num_days - 1) % num_days;
        let pat_idx = *cyc.days.add(prev_idx as usize) as usize;
        let pat_count = usize::from(get::<u16>(b + GLOB_DAY_PATTERNS_COUNT));
        if pat_idx >= pat_count {
            return orig(state);
        }
        let pat_base = get::<usize>(b + GLOB_DAY_PATTERNS_PTR);
        pat_base + pat_idx * std::mem::size_of::<DayPattern>()
    })
    .unwrap_or_else(|_| orig(state))
}

extern "system" fn hook_weather_clock_load(save_buf: usize) -> u64 {
    let orig: extern "system" fn(usize) -> u64 =
        unsafe { std::mem::transmute(ORIG_WEATHER_CLOCK_LOAD.load(Ordering::Acquire)) };
    let ret = orig(save_buf);
    let _ = std::panic::catch_unwind(|| {
        PENDING_SEASON_SYNC.store(true, Ordering::Release);
        if let Ok(mut wd) = watchdog().lock() {
            wd.on_save_loaded();
        }
        log_line("Save loaded: scheduled Story Seasons & stuck-save-lock check");
    });
    ret
}

unsafe fn release_weather_lock_on_game_thread(b: usize, reason: &str, smooth_sec: f32) {
    unsafe {
        lock_mutex(b);
        let old_force = get::<i32>(b + GLOB_FORCE_TYPE_IDX);
        let old_freeze = get::<u8>(b + GLOB_FREEZE_WEATHER);

        put::<u8>(b + GLOB_FREEZE_WEATHER, 0);
        put::<i32>(b + GLOB_OVERRIDE_TYPE_IDX, -1);
        put::<u8>(b + GLOB_RELEASE_PENDING, 0);
        if get::<i32>(b + GLOB_OVER_TYPE_IDX) != -1 && get::<u8>(b + GLOB_PERSIST_AFTER_OVER) == 1 {
            put::<u8>(b + GLOB_PERSIST_AFTER_OVER, 0);
        }

        let mut blended_to: Option<u32> = None;
        if get::<i32>(b + GLOB_FORCE_TYPE_IDX) >= 0 {
            // Try a smooth overtime blend into the current scheduled dynamic weather first.
            let mut clk = get::<DateTime>(b + GLOB_CLOCK);
            if smooth_sec > 0.5 && weather_tables_ready(b) && clock_is_valid(&clk) {
                let day_off = get::<i32>(b + GLOB_DAY_OFFSET);
                let time_off = get::<f32>(b + GLOB_TIME_OFFSET);
                add_days(b, &mut clk, day_off);
                add_seconds(b, &mut clk, (time_off * 86_400.0) as i32);
                let mut sd = SeasonDayState::default();
                let mut out = WeatherEvalOut::default();
                eval_dynamic_at_date(b, &mut clk, &mut sd, &mut out);
                clear_forced_weather(b);
                start_overtime_weather(b, out.next_type, smooth_sec, 0);
                blended_to = Some(out.next_type);
            } else {
                hook_clear_weather_persist();
                if get::<i32>(b + GLOB_FORCE_TYPE_IDX) >= 0 && get::<i32>(b + GLOB_OVER_TYPE_IDX) == -1 {
                    clear_forced_weather(b);
                }
            }
        }
        unlock_mutex(b);

        if let Some(dst) = blended_to {
            log_line(&format!(
                "Fix 7: smoothly blending orphaned lock (force=#{old_force}, frozen={old_freeze}) -> dynamic #{dst} over {smooth_sec:.0}s ({reason})"
            ));
        } else {
            log_line(&format!(
                "Fix 7: released orphaned weather lock (force=#{old_force}, frozen={old_freeze}) — {reason}"
            ));
        }
    }
}

unsafe fn sync_season_on_game_thread(b: usize, target_rank: i32, chapter_num: u8) {
    if !(0..MAX_SUBSEASONS as i32).contains(&target_rank) {
        return;
    }
    let dst_ci = (target_rank as usize) / 2;
    let dst_si = (target_rank as usize) % 2;
    unsafe {
        let set_count = usize::from(get::<u16>(b + GLOB_WEATHER_SET_COUNT));
        let sets = get::<*const SetEntry>(b + GLOB_WEATHER_SETS_PTR);
        if sets.is_null() || dst_ci >= set_count {
            return;
        }
        let set = *sets.add(dst_ci);
        if set.cycles.is_null() || dst_si >= usize::from(set.count) {
            return;
        }
        let cyc = *set.cycles.add(dst_si);
        let cur_ci = get::<u32>(b + GLOB_ACTIVE_CYCLE_IDX);
        let cur_si = get::<u32>(b + GLOB_ACTIVE_SEASON_IDX);

        lock_mutex(b);
        set_weather_cycle_season(b, set.hash, cyc.hash);
        unlock_mutex(b);
        log_line(&format!(
            "Fix 6 (Story Seasons): Chapter {chapter_num} synced ({cur_ci}, {cur_si}) [{}] -> ({dst_ci}, {dst_si}) [{}] (DOY {}, {} day patterns)",
            subseason_label(cur_ci, cur_si),
            subseason_label(dst_ci as u32, dst_si as u32),
            cyc.day_of_year,
            cyc.count
        ));
    }
}

extern "system" fn hook_update_dynamic() {
    let b = base();

    let _ = std::panic::catch_unwind(|| unsafe {
        let hold = get::<i32>(b + GLOB_HOLD_UNTIL_EPOCH_SEC);
        if hold > 0 {
            let clk = get::<DateTime>(b + GLOB_CLOCK);
            if clock_is_valid(&clk) {
                let mut shifted = clk;
                let day_off = get::<i32>(b + GLOB_DAY_OFFSET);
                let time_off = get::<f32>(b + GLOB_TIME_OFFSET);
                add_days(b, &mut shifted, day_off);
                add_seconds(b, &mut shifted, (time_off * 86_400.0) as i32);
                let now_sec = i64::from(epoch_seconds(b, &shifted, 1970));
                let hold64 = i64::from(hold);
                if hold64 < now_sec || hold64 > now_sec + 86_400 {
                    put::<i32>(b + GLOB_HOLD_UNTIL_EPOCH_SEC, 0);
                }
            }
        }
    });

    let orig: extern "system" fn() =
        unsafe { std::mem::transmute(ORIG_UPDATE_DYNAMIC.load(Ordering::Acquire)) };
    orig();

    let _ = std::panic::catch_unwind(|| unsafe {
        if !weather_tables_ready(b) {
            return;
        }
        let clk = get::<DateTime>(b + GLOB_CLOCK);
        if !clock_is_valid(&clk) {
            return;
        }

        let _ = ensure_season_map(b);
        let c = cfg();

        let cur_ci = get::<u32>(b + GLOB_ACTIVE_CYCLE_IDX);
        let cur_si = get::<u32>(b + GLOB_ACTIVE_SEASON_IDX);
        let (story_min_rank, chapter_num) = query_story_stage(b);

        if !LOGGED_TABLES_READY.swap(true, Ordering::Relaxed) {
            let sets = get::<*const SetEntry>(b + GLOB_WEATHER_SETS_PTR);
            let cyc = *(*sets.add(cur_ci as usize)).cycles.add(cur_si as usize);
            log_line(&format!(
                "Weather engine online: active=({cur_ci}, {cur_si}) [{}], schedule={} days, DOY={}, story_chapter={} (min_rank={story_min_rank})",
                subseason_label(cur_ci, cur_si),
                cyc.count,
                cyc.day_of_year,
                chapter_num
            ));
        }

        let now = Instant::now();
        let on_mission = get::<u8>(b + GLOB_ON_MISSION_FLAG);
        let active_presets = get_active_preset_count(b);
        let clock_paused = get::<u8>(b + GLOB_CLOCK_PAUSED_FLAG);
        let force_type = get::<i32>(b + GLOB_FORCE_TYPE_IDX);
        let over_type = get::<i32>(b + GLOB_OVER_TYPE_IDX);
        let pers_after = get::<u8>(b + GLOB_PERSIST_AFTER_OVER);
        let rel_pending = get::<u8>(b + GLOB_RELEASE_PENDING);
        let frozen = get::<u8>(b + GLOB_FREEZE_WEATHER);
        let script_prev = get::<i32>(b + GLOB_SCRIPT_TRANS_PREV);
        let script_next = get::<i32>(b + GLOB_SCRIPT_TRANS_NEXT);
        let cur_rank = (cur_ci * 2 + cur_si) as i32;

        let release_in_flight = rel_pending != 0 || (over_type != -1 && pers_after == 0);
        let script_trans_active = script_prev != -1 && script_next != -1;
        let in_mission_or_preset = on_mission != 0 || active_presets > 0;
        let has_lock = force_type >= 0 || frozen != 0;

        let mut release_reason: Option<&'static str> = None;
        let mut log_manual = false;
        let mut sync_target: Option<i32> = None;

        if let Ok(mut wd) = watchdog().lock() {
            let elapsed_sec = wd
                .last_tick_at
                .map(|prev| now.saturating_duration_since(prev).as_secs_f32().min(0.25))
                .unwrap_or(0.0);
            wd.last_tick_at = Some(now);

            let sec_key = clk.hour * 3600 + clk.minute * 60 + clk.second;
            if sec_key != wd.last_clock_sec_key {
                wd.last_clock_sec_key = sec_key;
                wd.last_clock_adv_at = Some(now);
            }
            let clock_running = clock_paused == 0
                && wd
                    .last_clock_adv_at
                    .is_some_and(|t0| now.saturating_duration_since(t0) < CLOCK_RUNNING_WINDOW);

            if story_min_rank != wd.last_story_rank {
                if wd.last_story_rank >= 0 && story_min_rank > wd.last_story_rank {
                    PENDING_SEASON_SYNC.store(true, Ordering::Release);
                }
                wd.last_story_rank = story_min_rank;
            }

            if c.story_seasons && PENDING_SEASON_SYNC.load(Ordering::Acquire) {
                if story_min_rank <= cur_rank {
                    PENDING_SEASON_SYNC.store(false, Ordering::Release);
                } else if !in_mission_or_preset
                    && !has_lock
                    && over_type == -1
                    && !script_trans_active
                {
                    PENDING_SEASON_SYNC.store(false, Ordering::Release);
                    sync_target = Some(story_min_rank);
                }
            }

            let (rel, manual_note) = wd.step_lock(
                &c,
                in_mission_or_preset,
                has_lock,
                release_in_flight,
                script_trans_active,
                force_type,
                frozen,
                clock_running,
                elapsed_sec,
            );
            release_reason = rel;
            log_manual = manual_note;
        }

        if log_manual {
            log_line(&format!(
                "Manual/trainer weather detected in free roam (force=#{force_type}, frozen={frozen}) — keeping active (watchdog hands-off)"
            ));
        }
        if let Some(target_rank) = sync_target {
            sync_season_on_game_thread(b, target_rank, chapter_num);
        }
        if let Some(why) = release_reason {
            release_weather_lock_on_game_thread(b, why, c.smooth_release_sec);
        }
    });
}

// ---------------------------------------------------------------------------
// PE verification & hook installation
// ---------------------------------------------------------------------------

unsafe fn read_pe_timestamp(image_base: usize) -> Option<u32> {
    unsafe {
        let mz = get::<u16>(image_base);
        if mz != 0x5A4D {
            return None;
        }
        let e_lfanew = get::<u32>(image_base + 0x3C) as usize;
        if e_lfanew > 0x1000 {
            return None;
        }
        let pe_sig = get::<u32>(image_base + e_lfanew);
        if pe_sig != 0x0000_4550 {
            return None;
        }
        Some(get::<u32>(image_base + e_lfanew + 8))
    }
}

pub unsafe fn install(image_base: usize) {
    if matches!(
        std::env::var("CNF_WEATHER_FIX")
            .ok()
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "off" | "false" | "no")
    ) {
        log_line("Disabled via CNF_WEATHER_FIX=0");
        return;
    }

    let Some(ts) = (unsafe { read_pe_timestamp(image_base) }) else {
        log_line(&format!("Aborting: invalid PE header at {image_base:#x}"));
        return;
    };
    if ts != EXPECTED_PE_TIMESTAMP {
        log_line(&format!(
            "Aborting: unsupported title PE timestamp {ts:#010x} (expected {EXPECTED_PE_TIMESTAMP:#010x} for 1.0.2.1)"
        ));
        return;
    }

    BASE_ADDR.store(image_base, Ordering::Release);

    let mut arena = match TrampolineArena::near(image_base) {
        Ok(a) => a,
        Err(e) => {
            log_line(&format!("Aborting: could not allocate nearby trampoline arena: {e}"));
            return;
        }
    };

    struct Spec {
        name: &'static str,
        rva: usize,
        entry: &'static [u8],
        rip_rel: &'static [usize],
        hook: usize,
        orig: &'static AtomicUsize,
    }

    let specs = [
        Spec {
            name: "clear_weather_persist",
            rva: RVA_CLEAR_WEATHER_PERSIST,
            entry: &[0x8B, 0x0D, 0xB6, 0xDC, 0xC8, 0x06],
            rip_rel: &[2],
            hook: hook_clear_weather_persist as *const () as usize,
            orig: &ORIG_CLEAR_WEATHER_PERSIST,
        },
        Spec {
            name: "reset_weather_overrides",
            rva: RVA_RESET_WEATHER_OVERRIDES,
            entry: &[0x56, 0x48, 0x83, 0xEC, 0x20],
            rip_rel: &[],
            hook: hook_reset_weather_overrides as *const () as usize,
            orig: &ORIG_RESET_WEATHER_OVERRIDES,
        },
        Spec {
            name: "find_weather_in_season",
            rva: RVA_FIND_WEATHER_IN_SEASON,
            entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
            rip_rel: &[],
            hook: hook_find_weather_in_season as *const () as usize,
            orig: &ORIG_FIND_WEATHER_IN_SEASON,
        },
        Spec {
            name: "get_prev_day_pattern",
            rva: RVA_GET_PREV_DAY_PATTERN,
            entry: &[0x8B, 0x11, 0x48, 0x8B, 0x05, 0x2F, 0x56, 0x7D, 0x08],
            rip_rel: &[5],
            hook: hook_get_prev_day_pattern as *const () as usize,
            orig: &ORIG_GET_PREV_DAY_PATTERN,
        },
        Spec {
            name: "update_dynamic",
            rva: RVA_UPDATE_DYNAMIC,
            entry: &[0x56, 0x48, 0x83, 0xEC, 0x50],
            rip_rel: &[],
            hook: hook_update_dynamic as *const () as usize,
            orig: &ORIG_UPDATE_DYNAMIC,
        },
        Spec {
            name: "weather_clock_load",
            rva: RVA_WEATHER_CLOCK_LOAD,
            entry: &[0x56, 0x48, 0x83, 0xEC, 0x20],
            rip_rel: &[],
            hook: hook_weather_clock_load as *const () as usize,
            orig: &ORIG_WEATHER_CLOCK_LOAD,
        },
    ];

    let mut prepared: Vec<PreparedDetour> = Vec::with_capacity(specs.len());
    for s in &specs {
        match unsafe {
            prepare_detour(
                &mut arena,
                s.name,
                image_base + s.rva,
                s.entry,
                s.rip_rel,
                s.hook,
                s.orig,
            )
        } {
            Ok(p) => prepared.push(p),
            Err(e) => log_line(&format!("[SKIP] {e}")),
        }
    }

    if let Err(e) = arena.seal_executable() {
        log_line(&format!("Aborting: {e}"));
        return;
    }
    let _ = ARENA.set(Mutex::new(arena));

    let mut installed = 0usize;

    match unsafe {
        patch_bytes(
            image_base + RVA_OVERTIME_PERSIST_PATCH,
            Some(&[0x41, 0xB0, 0x01]),
            &[0x41, 0x88, 0xD8],
        )
    } {
        Ok(()) => installed += 1,
        Err(e) => log_line(&format!("[SKIP] overtime_persist_patch: {e}")),
    }

    for p in &prepared {
        match unsafe { patch_bytes(p.target, None, &p.patch_bytes) } {
            Ok(()) => installed += 1,
            Err(e) => log_line(&format!("[SKIP] {}: {e}", p.name)),
        }
    }

    let c = cfg();
    log_line(&format!(
        "Installed {installed}/7 weather & Story Seasons hooks on title @ {image_base:#x} (PE {ts:#010x}; story_seasons={}, watchdog={}, manual_timeout={}s, smooth_release={}s)",
        c.story_seasons,
        c.watchdog,
        c.freeroam_manual_timeout_sec,
        c.smooth_release_sec
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_trainer_weather_in_freeroam_is_kept_indefinitely() {
        let c = Config::default();
        let mut wd = WatchdogState::default();

        // Normal dynamic free roam first
        assert_eq!(wd.step_lock(&c, false, false, false, false, -1, 0, true, 1.0), (None, false));

        // Player picks Thunderstorm (#43) in ViceMenu while in free roam
        let (rel, logged) = wd.step_lock(&c, false, true, false, false, 43, 0, true, 1.0);
        assert_eq!(rel, None);
        assert!(logged, "logs once when manual trainer weather is detected");

        // Even after 600 seconds of driving & autosaves, manual weather is NOT killed!
        for _ in 0..600 {
            let (rel, logged_again) = wd.step_lock(&c, false, true, false, false, 43, 0, true, 1.0);
            assert_eq!(rel, None);
            assert!(!logged_again);
        }
    }

    #[test]
    fn orphaned_mission_lock_releases_after_post_mission_grace() {
        let c = Config::default();
        let mut wd = WatchdogState::default();

        // Mission sets forced weather #12
        assert_eq!(wd.step_lock(&c, true, true, false, false, 12, 0, true, 1.0), (None, false));
        assert_eq!(wd.lock_origin, LockOrigin::MissionOrPreset);

        // Mission ends, lock #12 lingers for 14s -> not yet released
        for _ in 0..14 {
            assert_eq!(wd.step_lock(&c, false, true, false, false, 12, 0, true, 1.0), (None, false));
        }
        // 15th second -> released!
        assert_eq!(
            wd.step_lock(&c, false, true, false, false, 12, 0, true, 1.0),
            (Some("post-mission orphaned lock"), false)
        );
    }

    #[test]
    fn save_loaded_stuck_lock_releases_after_post_load_grace_unless_trainer_changes_it() {
        let c = Config::default();
        let mut wd = WatchdogState::default();

        // Save loads with stuck weather #7
        wd.on_save_loaded();
        assert_eq!(wd.step_lock(&c, false, true, false, false, 7, 0, true, 1.0), (None, false));
        assert_eq!(wd.lock_origin, LockOrigin::SaveLoad);

        for _ in 0..28 {
            assert_eq!(wd.step_lock(&c, false, true, false, false, 7, 0, true, 1.0), (None, false));
        }
        // 30s reached -> heals the save's stuck lock!
        assert_eq!(
            wd.step_lock(&c, false, true, false, false, 7, 0, true, 1.0),
            (Some("save-loaded stuck lock"), false)
        );

        // Now suppose another save loads with #7, and 5s later player manually picks #43 in trainer:
        wd.on_save_loaded();
        assert_eq!(wd.step_lock(&c, false, true, false, false, 7, 0, true, 5.0), (None, false));
        let (rel, logged) = wd.step_lock(&c, false, true, false, false, 43, 0, true, 1.0);
        assert_eq!(rel, None);
        assert!(logged);
        assert_eq!(wd.lock_origin, LockOrigin::ManualFreeRoam);
    }

    #[test]
    fn ini_parser_reads_custom_settings() {
        let c = parse_ini("story_seasons = 0\nsmooth_release_sec = 40\nfreeroam_manual_timeout_sec = 120\n");
        assert!(!c.story_seasons);
        assert_eq!(c.smooth_release_sec, 40.0);
        assert_eq!(c.freeroam_manual_timeout_sec, 120.0);
    }
}
