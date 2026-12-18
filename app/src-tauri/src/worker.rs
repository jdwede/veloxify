//! The background worker: idle while CS2 runs; once it's closed, import new demos and render the
//! latest session's highlights (best first), then notify.

use crate::settings::{data_dir, Seen, Settings};
use crate::{faceit, mapicons, system};
use cs2hl_core::faceit::Faceit;
use cs2hl_core::ingest::{self, Added};
use cs2hl_core::library::{Index, MatchEntry, HIGHLIGHT_RULES};
use cs2hl_render::batch::{self, Event, Scope};
use cs2hl_render::profile::Profile;
use serde::Serialize;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::image::Image;
use tauri::menu::MenuItem;
use tauri::{AppHandle, Emitter, Wry};
use tauri_plugin_notification::NotificationExt;

const DEMO_EXTS: &[&str] = &[".dem", ".dem.gz", ".dem.zst", ".dem.bz2"];
/// How often to look for new demos while idle.
const POLL: Duration = Duration::from_secs(30);
/// How often to refresh FACEIT level, ELO and matches while idle (also right after CS2 closes).
const FACEIT_EVERY: Duration = Duration::from_secs(15 * 60);
/// How often to look again for FACEIT demos to get on their own (and after each such run).
const AUTO_DEMOS_EVERY: Duration = Duration::from_secs(20 * 60);
/// While CS2 is open: a light refresh (newest matches only) so a session's finished matches show
/// up between games.
const FACEIT_WHILE_PLAYING: Duration = Duration::from_secs(2 * 60);

pub enum Job {
    /// Check for new demos and render now instead of waiting for the next poll.
    Now,
    /// Render these matches' pending highlights (e.g. an older day opened in the app).
    Render(Vec<String>),
    /// Refresh FACEIT data now (settings changed).
    Faceit,
    /// Render these clips now (match id, highlight or lowlight id): Watch on a lowlight, or a
    /// clip removed for space.
    RenderClips(Vec<(String, String)>),
    /// Import these demos (file names in Veloxify's demos folder) again even though they were
    /// looked at before: Get demos found them downloaded but not in the library.
    Import(Vec<String>),
    /// Film these grenade lineups' videos now (lineup ids).
    RenderLineups(Vec<String>),
    /// Filming was stopped for a moment (to share a clip): automatic filming carries on.
    Resume,
    /// Look for new Premier matches now (the setting was turned on).
    Premier,
    /// Don't wait out the time after playing: film now (until the next game).
    FilmNow,
}

/// What a render run makes.
enum Batch {
    Clips(Scope),
    /// Lineup videos: these, or the most thrown still without one.
    Lineups(Option<Vec<String>>),
}

/// Lineup videos filmed per automatic run (about 20 s each).
const LINEUPS_PER_RUN: usize = 40;

/// Bumped each time the user asks for something to be filmed (a clip, a lineup, a match's
/// highlights): an automatic lineup batch gives way to it (see [`Worker::run_batch`]).
static ASKED: AtomicU64 = AtomicU64::new(0);

/// The user asked for something to be filmed: lineup videos filming on their own make way for it.
pub fn asked() {
    ASKED.fetch_add(1, Ordering::SeqCst);
}

/// A match's demo isn't on Valve's servers until a few minutes after it ends: asked again this often.
const PREMIER_RETRY: Duration = Duration::from_secs(5 * 60);

/// An import that fails with an error (not a skip) is tried again on later passes, up to this
/// many times, before the demo is left alone.
const IMPORT_TRIES: u32 = 3;

#[derive(Debug, Clone, Serialize, Default)]
pub struct Status {
    /// "idle", "waiting" (CS2 running), "importing", "rendering", "error"
    pub state: String,
    pub message: String,
    pub done: usize,
    pub total: usize,
    /// While rendering, what: "highlights", "lowlights", "clips" (both, on request) or "lineups".
    pub kind: String,
    /// Lineup videos waiting for later batches.
    pub more: usize,
    /// When this batch of filming started (Unix seconds; 0 when not filming), for the elapsed time
    /// and the time left.
    pub since: u64,
    /// Automatic filming waits until then (Unix seconds; 0 when it isn't waiting): a while after
    /// you last played, so CS2 isn't started while you might be queueing for the next game.
    pub wait_until: u64,
}

/// When CS2 was last seen running (Unix seconds), kept in the app's data folder so a restart of
/// Veloxify still waits.
fn last_played_path() -> PathBuf {
    data_dir().join("last_played")
}
fn now_s() -> i64 {
    chrono::Utc::now().timestamp()
}

/// What a batch films, in words: "highlights", "lowlights", "clips", "lineup videos".
fn kind_noun(kind: &str) -> &'static str {
    match kind {
        "lineups" => "lineup videos",
        "lowlights" => "lowlights",
        "clips" => "clips",
        _ => "highlights",
    }
}

pub struct Worker {
    app: AppHandle,
    settings: Arc<Mutex<Settings>>,
    status: Arc<Mutex<Status>>,
    seen: Seen,
    /// Imports that failed this run: demo key -> attempts.
    failed: HashMap<String, u32>,
    /// Set by "Stop rendering" (tray/window); the render stops at the next safe point.
    pub abort: Arc<AtomicBool>,
    stop_item: Option<MenuItem<Wry>>,
    /// Which of `TRAY_ICONS` the tray shows now.
    tray_icon: Cell<Option<usize>>,
    /// When filming last stopped because CS2 stopped drawing: no filming until there's input.
    not_drawing: Cell<Option<Instant>>,
    /// When CS2 last didn't open for filming (Steam waiting on a message...), kept crashing, or
    /// filming stopped on an error, and the status saying so: filming waits [`NOT_STARTED_WAIT`]
    /// instead of trying again and again.
    not_started: RefCell<Option<(Instant, String)>>,
    /// Matches re-read so far in this run of re-reading (it goes a minute at a time), so the count
    /// carries on instead of starting over each minute.
    reread_done: Cell<usize>,
    /// The same for matches analyzed again after a change to the highlight rules.
    rules_done: Cell<usize>,
    /// When automatic work waits until (Unix seconds; 0: not waiting), shown in the status.
    wait_until: Cell<u64>,
}

/// How long filming waits after CS2 didn't open for it, or crashed.
/// Filming on its own goes this many clips at a time (newest first), so new demos are fetched and
/// analyzed in between rather than after a night of older clips.
const AUTO_FILM_BATCH: usize = 30;
const NOT_STARTED_WAIT: Duration = Duration::from_secs(30 * 60);
/// Filming with no progress (no clip started, finished or logged) for this long has hung: it's
/// stopped, Veloxify's own CS2 is closed if it won't stop, and filming tries again later.
const FILM_STALL: Duration = Duration::from_secs(10 * 60);
/// CS2 stopped drawing (the screen asleep...): filming tries again after this long, even with
/// nobody at the PC (the screen is turned on first).
const NOT_DRAWING_RETRY: Duration = Duration::from_secs(30 * 60);

/// The tray icon tells at a glance what CS2 is up to: green = CS2 closed (Veloxify is free to
/// work), red = Veloxify has CS2 open, clipping, plain = you're playing (Veloxify waits).
const TRAY_ICONS: [&[u8]; 3] = [
    include_bytes!("../icons/tray-ready.png"),
    include_bytes!("../icons/tray-clipping.png"),
    include_bytes!("../icons/tray-playing.png"),
];

impl Worker {
    pub fn new(app: AppHandle, settings: Arc<Mutex<Settings>>, status: Arc<Mutex<Status>>, abort: Arc<AtomicBool>, stop_item: Option<MenuItem<Wry>>) -> Self {
        Self { app, settings, status, seen: Seen::load(), failed: HashMap::new(), abort, stop_item, tray_icon: Cell::new(None), not_drawing: Cell::new(None), not_started: RefCell::new(None), reread_done: Cell::new(0), rules_done: Cell::new(0), wait_until: Cell::new(0) }
    }

    fn set(&self, state: &str, message: impl Into<String>, done: usize, total: usize) {
        // What's rendering stays known through the batch.
        let (kind, more, since) = {
            let cur = self.status.lock().unwrap();
            if state == "rendering" {
                // The batch's start: kept while it films, set when filming starts.
                let since = if cur.state == "rendering" && cur.since > 0 {
                    cur.since
                } else {
                    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
                };
                (cur.kind.clone(), cur.more, since)
            } else {
                (String::new(), 0, 0)
            }
        };
        let s = Status { state: state.into(), message: message.into(), done, total, kind, more, since, wait_until: self.wait_until.get() };
        let changed_state = self.status.lock().unwrap().state != s.state;
        if changed_state || self.status.lock().unwrap().message != s.message {
            vlog!("[{}] {}", s.state, s.message);
        }
        *self.status.lock().unwrap() = s.clone();
        let _ = self.app.emit("veloxify://status", s.clone());
        if let Some(tray) = self.app.tray_by_id("tray") {
            let busy = s.state == "rendering";
            let tip = match s.state.as_str() {
                "rendering" if s.total > 0 => format!("Veloxify: filming {} {}/{} (CS2 in use)", kind_noun(&s.kind), (s.done + 1).min(s.total), s.total),
                "rendering" => format!("Veloxify: starting CS2 to film {}", kind_noun(&s.kind)),
                "importing" => format!("Veloxify: {}", s.message),
                "waiting" if self.not_started.borrow().is_some() => format!("Veloxify: {}", s.message),
                "waiting" => "Veloxify: waiting for CS2 to close".to_string(),
                "error" => format!("Veloxify: {}", s.message),
                _ if s.wait_until > 0 => match chrono::DateTime::from_timestamp(s.wait_until as i64, 0) {
                    Some(t) => format!("Veloxify: up to date, films at {}", t.with_timezone(&chrono::Local).format("%-I:%M %p")),
                    None => "Veloxify: up to date".to_string(),
                },
                _ => "Veloxify: up to date".to_string(),
            };
            let _ = tray.set_tooltip(Some(tip));
            let icon = match s.state.as_str() {
                "rendering" => 1,
                "waiting" => 2,
                _ => 0,
            };
            if self.tray_icon.get() != Some(icon) {
                if let Ok(img) = Image::from_bytes(TRAY_ICONS[icon]) {
                    let _ = tray.set_icon(Some(img));
                    self.tray_icon.set(Some(icon));
                }
            }
            if changed_state {
                if let Some(item) = &self.stop_item {
                    let _ = item.set_enabled(busy);
                }
            }
        }
    }

    fn notify(&self, title: &str, body: &str) {
        let _ = self.app.notification().builder().title(title).body(body).show();
    }

    fn library_changed(&self) {
        let _ = self.app.emit("veloxify://library", ());
    }

    pub fn run(mut self, jobs: Receiver<Job>) {
        let mut pending_render: Vec<String> = vec![];
        let mut pending_clips: Vec<(String, String)> = vec![];
        let mut pending_lineups: Vec<String> = vec![];
        let mut last_faceit: Option<Instant> = None;
        // When to next look for FACEIT matches whose demo to get on its own (sooner after the
        // FACEIT match list changes).
        let mut auto_demos_next = Instant::now();
        let mut icons_checked = false;
        let mut was_playing = false;
        // FACEIT data the index hasn't caught up with (changed while CS2 was open). Starts true so
        // the index is rebuilt once per launch, e.g. after an update changed how it's built.
        let mut faceit_dirty = true;
        // Clips recorded without sound are found once per launch.
        let mut clips_audio_checked = false;
        // Match insights to (re)build: checked once at start, then after imports and rebuilds.
        let mut insights_pending = true;
        // The user's CS2 setup (resolution, sensitivity, mouse) is recorded once per launch too.
        let mut setup_checked = false;
        // Lineup videos still to get their picture and stutter check (once per launch, then done).
        let mut lineups_checked = false;
        // Filming was stopped (Stop rendering, CS2 or a FACEIT match wanted): no more automatic
        // filming until they've played again, as the notification says ("more after your next
        // game"). What they ask for still films, and so do new matches' highlights (demos got
        // after the stop): lineup videos wait for the next game.
        let mut held = false;
        let mut lineups_held = false;
        // When to ask Valve for new Premier matches: at start, after each time you play, and
        // again while a match's demo isn't uploaded yet.
        let mut premier_next: Option<Instant> = Some(Instant::now());
        let mut premier_fails = 0u32;
        // When CS2 last ran (saved, so a restart still waits), and "Film now" pressed since.
        let mut last_played: i64 = std::fs::read_to_string(last_played_path()).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0);
        // Played while Veloxify wasn't running: Steam's log says when your own CS2 last closed.
        if let Some(t) = cs2hl_render::steam::last_played() {
            last_played = last_played.max(t);
        }
        let mut film_now = false;
        // Each press of "Film now" also ends a wait after CS2 didn't open (or crashed), once:
        // `film_now` stays on until the next game, for the wait after playing.
        let mut pressed = false;
        // A new version may read demos the last one couldn't (CS2 updates change the demo format):
        // those are analyzed again, once.
        self.retry_unreadable_demos();
        // Clips whose recording never started (CS2 minimized) weren't their fault: film them again.
        let lib = self.settings.lock().unwrap().library_dir.clone();
        match cs2hl_render::batch::clear_capture_errors(&lib) {
            0 => {}
            n => vlog!("{n} clips whose recording never started: they'll be filmed again"),
        }
        // Right tray color from the start (the first import can take a while).
        self.set(if system::cs2_running() { "waiting" } else { "idle" }, "Starting", 0, 0);
        loop {
            // An update is downloading (Veloxify closes for the installer) or a 3D replay is being
            // prepared: nothing new starts meanwhile.
            if crate::updater::updating() || crate::viewer::busy() {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            if system::cs2_running() {
                // Nothing heavy while the user may be playing: no demo parsing, rendering or
                // re-indexing. Only FACEIT's newest matches, so finished games show between games.
                was_playing = true;
                film_now = false;
                premier_next = Some(Instant::now());
                last_played = now_s();
                let _ = std::fs::write(last_played_path(), last_played.to_string());
                self.set("waiting", "CS2 is running. Finished matches show up as you play; demos and clips are processed after you close CS2.", 0, 0);
                let settings = self.settings.lock().unwrap().clone();
                if settings.faceit_enabled && last_faceit.map_or(true, |t| t.elapsed() > FACEIT_WHILE_PLAYING) {
                    if let Some(me) = settings.steamid64.or_else(system::active_steam_user) {
                        if self.refresh_faceit(&settings, me, true) {
                            faceit_dirty = true;
                            self.library_changed();
                        }
                    }
                    last_faceit = Some(Instant::now());
                }
                match jobs.recv_timeout(Duration::from_secs(20)) {
                    Ok(Job::Render(ids)) => pending_render.extend(ids),
                    Ok(Job::RenderClips(items)) => pending_clips.extend(items),
                    Ok(Job::Faceit) => (last_faceit, faceit_dirty) = (None, true),
                    Ok(Job::Import(files)) => self.forget(&files),
                    Ok(Job::RenderLineups(ids)) => pending_lineups.extend(ids),
                    Ok(Job::Resume) => (held, lineups_held) = (false, false),
                    Ok(Job::Premier) => premier_next = Some(Instant::now()),
                    Ok(Job::FilmNow) => (film_now, pressed) = (true, true),
                    Err(RecvTimeoutError::Disconnected) => return,
                    _ => {}
                }
                continue;
            }
            // While Get demos downloads, each demo is analyzed as soon as it's in (the match's
            // stats show right away); filming and the rest wait until the downloads are done.
            if crate::demos::downloading(&self.app) {
                let settings = self.settings.lock().unwrap().clone();
                if let Some(me) = settings.steamid64.or_else(system::active_steam_user) {
                    if self.import(&settings, me) {
                        faceit_dirty = true;
                    }
                }
                match jobs.recv_timeout(Duration::from_secs(5)) {
                    Ok(Job::Render(ids)) => pending_render.extend(ids),
                    Ok(Job::RenderClips(items)) => pending_clips.extend(items),
                    Ok(Job::Faceit) => (last_faceit, faceit_dirty) = (None, true),
                    Ok(Job::Import(files)) => self.forget(&files),
                    Ok(Job::RenderLineups(ids)) => pending_lineups.extend(ids),
                    Ok(Job::Resume) => (held, lineups_held) = (false, false),
                    Ok(Job::Premier) => premier_next = Some(Instant::now()),
                    Ok(Job::FilmNow) => (film_now, pressed) = (true, true),
                    Err(RecvTimeoutError::Disconnected) => return,
                    _ => {}
                }
                continue;
            }
            let settings = self.settings.lock().unwrap().clone();
            let Some(me) = settings.steamid64.or_else(system::active_steam_user) else {
                self.set("error", "Log in to Steam so Veloxify knows whose highlights to make.", 0, 0);
                if matches!(jobs.recv_timeout(POLL), Err(RecvTimeoutError::Disconnected)) {
                    return;
                }
                continue;
            };
            // Steam is back (e.g. after logging out and in again): that message no longer applies.
            if self.status.lock().unwrap().message.starts_with("Log in to Steam") {
                self.set("idle", "Up to date", 0, 0);
            }
            // CS2 is closed and nothing's rendering: if a render was cut short, put the user's
            // own video settings back before they next start CS2.
            if !clips_audio_checked {
                clips_audio_checked = true;
                let n = batch::mark_silent_clips(&settings.library_dir, me);
                if n > 0 {
                    vlog!("{n} clips have no sound");
                    self.library_changed();
                }
            }
            if cs2hl_render::session::repair_cut_short_render(me) {
                vlog!("put back your CS2 video settings after a render was cut short");
            }
            // After playing, nothing that starts CS2 (filming, the Premier check) and no long
            // background re-reading until a while has passed: they may only be between games.
            // What they ask for still films right away, and "Film now" ends the wait.
            let wait_until = if film_now || settings.film_wait_min == 0 { 0 } else { last_played + settings.film_wait_min as i64 * 60 };
            let waiting = now_s() < wait_until;
            self.wait_until.set(if waiting { wait_until as u64 } else { 0 });
            // New Premier matches first: their demos are downloaded, then imported with the rest.
            if settings.premier_auto && premier_next.is_some() && !waiting {
                let due = premier_next.unwrap();
                if Instant::now() >= due && !system::cs2_running() {
                    premier_next = None;
                    self.set("importing", "Looking for new Premier matches", 0, 0);
                    let dest = crate::demos::demos_dir();
                    let _ = std::fs::create_dir_all(&dest);
                    let progress = |i: usize, n: usize| self.set("importing", format!("Downloading Premier match {} of {n}", i + 1), i, n);
                    match crate::premier::fetch_new(&settings.library_dir, me, &dest, &system::cs2_running, &progress) {
                        Ok(f) => {
                            premier_fails = 0;
                            if f.downloaded > 0 {
                                vlog!("premier: {} new match demo{} downloaded", f.downloaded, if f.downloaded == 1 { "" } else { "s" });
                            }
                            if f.waiting {
                                premier_next = Some(Instant::now() + PREMIER_RETRY);
                            }
                        }
                        Err(e) => {
                            vlog!("premier: {e:#}");
                            premier_fails += 1;
                            if premier_fails < 3 {
                                premier_next = Some(Instant::now() + Duration::from_secs(120));
                            }
                        }
                    }
                    self.set("idle", "Up to date", 0, 0);
                }
            }
            let imported = self.import(&settings, me);
            if imported || !settings.library_dir.join("my_stats.json").exists() || !settings.library_dir.join("lobby_clutches.json").exists() {
                let _ = cs2hl_core::details::write_benchmarks(&settings.library_dir, Some(me));
                let _ = batch::migrate_lineup_clips(&settings.library_dir);
            } else if !cs2hl_core::lineups::current(&settings.library_dir) {
                // The lineup rules changed in an update: regroup the throws already analyzed.
                let _ = cs2hl_core::lineups::write(&settings.library_dir);
                let _ = batch::migrate_lineup_clips(&settings.library_dir);
            }
            // Get demos started meanwhile: finish downloading before analyzing or rendering more.
            if crate::demos::downloading(&self.app) {
                continue;
            }
            if !icons_checked || imported {
                self.map_icons(&settings);
                icons_checked = true;
            }
            if settings.faceit_enabled && (was_playing || imported || last_faceit.map_or(true, |t| t.elapsed() > FACEIT_EVERY)) {
                // Real match times and ELO go into the index (and so the calendar and sessions).
                if self.refresh_faceit(&settings, me, false) || faceit_dirty {
                    let _ = ingest::rebuild_index(&settings.library_dir, me);
                    self.library_changed();
                    faceit_dirty = false;
                    auto_demos_next = Instant::now();
                }
                last_faceit = Some(Instant::now());
            }
            // New FACEIT matches' demos, on their own: newest first, after the wait after you
            // play. They're analyzed as each comes in, and filmed (newest first) after the run.
            if settings.faceit_enabled && settings.auto_demos && !waiting && Instant::now() >= auto_demos_next && !crate::demos::rate_limited() && !system::cs2_running() {
                auto_demos_next = Instant::now() + AUTO_DEMOS_EVERY;
                let items = crate::demos::auto_items(&settings.library_dir);
                if !items.is_empty() {
                    vlog!("demos on their own: {} FACEIT match{} to get, newest first", items.len(), if items.len() == 1 { "" } else { "es" });
                    if crate::demos::start_auto(&self.app, items) {
                        continue;
                    }
                }
            }
            // What they played with (CS2 has just written its settings): once at start, then each
            // time they close CS2 after playing.
            if was_playing || !setup_checked {
                setup_checked = true;
                if crate::tracking::record(&settings.library_dir, me) {
                    vlog!("your CS2 setup changed (or was recorded for the first time)");
                }
            }
            if was_playing {
                (held, lineups_held) = (false, false);
                *self.not_started.borrow_mut() = None;
            }
            // New matches (Get demos after filming was stopped): their highlights still film.
            if imported {
                held = false;
            }
            was_playing = false;
            // CS2 stopped drawing last time (monitor off...): film again once someone's at the PC
            // (keyboard or mouse input since then), something's asked for, or half an hour later
            // (filming turns the screen on first), so it doesn't wait all night.
            if let Some(since) = self.not_drawing.get() {
                let asked = !pending_clips.is_empty() || !pending_lineups.is_empty() || !pending_render.is_empty();
                if asked || (cs2hl_render::window::idle_ms() as u128) < since.elapsed().as_millis() || since.elapsed() >= NOT_DRAWING_RETRY {
                    self.not_drawing.set(None);
                }
            }
            // CS2 didn't open for filming last time (or crashed): try again after a while, or for
            // what's asked.
            let pressed_now = std::mem::take(&mut pressed);
            let since = self.not_started.borrow().as_ref().map(|(t, _)| *t);
            if let Some(since) = since {
                let asked = !pending_clips.is_empty() || !pending_lineups.is_empty() || !pending_render.is_empty();
                if asked || pressed_now || since.elapsed() >= NOT_STARTED_WAIT {
                    *self.not_started.borrow_mut() = None;
                }
            }
            // Clips and lineup videos you asked for come first.
            if self.can_film() && !pending_clips.is_empty() {
                held |= self.render(&settings, me, Scope::Items(std::mem::take(&mut pending_clips)));
            }
            if self.can_film() && !pending_lineups.is_empty() && !system::cs2_running() {
                held |= self.render_lineups(&settings, me, Some(std::mem::take(&mut pending_lineups)));
            }
            // Older matches' details (match page, insights, crosshairs) before automatic filming:
            // a minute at a time, until none are left (an update can make all of them stale).
            let (rebuilt, more_details) = if waiting { (false, false) } else { self.backfill_details(&settings, me, false, Duration::from_secs(60)) };
            if rebuilt {
                self.library_changed();
            }
            // Then matches analyzed with older highlight rules (an update changed them).
            let (updated, more_rules) = if more_details || waiting { (false, false) } else { self.update_highlights(&settings, me) };
            if updated {
                self.library_changed();
            }
            let more_details = more_details || more_rules;
            insights_pending |= rebuilt || imported || updated;
            // Lineup videos made before they had a full-size picture and a stutter check get them
            // (half a minute at a time; a choppy one is filmed again with the other lineups).
            if !lineups_checked && !system::cs2_running() {
                let (n, more) = batch::check_lineup_videos(&settings.library_dir, Duration::from_secs(30));
                if n > 0 {
                    vlog!("lineup videos: {n} checked for stutter{}", if more { ", more next time" } else { "" });
                    self.library_changed();
                }
                lineups_checked = !more;
            }
            if insights_pending && !system::cs2_running() {
                match cs2hl_core::insights::update(&settings.library_dir, Duration::from_secs(30)) {
                    Ok(0) => insights_pending = false,
                    Ok(n) => {
                        vlog!("match insights: {n} matches added");
                        self.library_changed();
                    }
                    Err(e) => {
                        vlog!("match insights: {e:#}");
                        insights_pending = false;
                    }
                }
            }
            if more_details && pending_render.is_empty() {
                // Still take what was asked for meanwhile (clips to render come first next time).
                while let Ok(job) = jobs.try_recv() {
                    match job {
                        Job::Render(ids) => pending_render.extend(ids),
                        Job::RenderClips(items) => pending_clips.extend(items),
                        Job::Faceit => (last_faceit, faceit_dirty) = (None, true),
                        Job::Import(files) => self.forget(&files),
                        Job::RenderLineups(ids) => pending_lineups.extend(ids),
                        Job::Resume => (held, lineups_held) = (false, false),
                        Job::Premier => premier_next = Some(Instant::now()),
                        Job::FilmNow => (film_now, pressed) = (true, true),
                        _ => {}
                    }
                }
                continue;
            }
            // Each kind films on its own switch (Settings): highlights, then lowlights, then lineups.
            if self.can_film() && ((!held && !waiting) || !pending_render.is_empty()) {
                // Unfilmed highlights, from the cache Match history uses (reading every match file
                // each pass would be slow).
                let unfilmed = || pending_highlights(&settings.library_dir).0 > 0;
                if (settings.auto_render && !held && !waiting && unfilmed()) || !pending_render.is_empty() {
                    let scope =
                        if pending_render.is_empty() { Scope::Recent } else { Scope::Matches(std::mem::take(&mut pending_render)) };
                    held |= self.render(&settings, me, scope);
                }
                // Highlights first, all of them (newest first, a batch at a time); lowlights and
                // lineup videos once none are left.
                let highlights_left = settings.auto_render && unfilmed();
                // Then the latest session's worst deaths, for the whiff analyzer.
                if settings.auto_lowlights && settings.lowlights_per_match > 0 && !held && !highlights_left && !waiting && self.can_film() && !system::cs2_running() {
                    let items = latest_lowlights(&settings.library_dir, settings.lowlights_per_match);
                    if !items.is_empty() {
                        held |= self.render(&settings, me, Scope::Items(items));
                    }
                }
                // Then grenade lineup videos, the most thrown first, a batch at a time. Anything
                // asked for meanwhile, and demos being downloaded (new matches), go first.
                if settings.auto_lineups && !held && !highlights_left && !lineups_held && !waiting && self.can_film() && !system::cs2_running() {
                    let seen = ASKED.load(Ordering::SeqCst);
                    let mut first = crate::demos::downloading(&self.app);
                    while let Ok(job) = jobs.try_recv() {
                        match job {
                            Job::Render(ids) => pending_render.extend(ids),
                            Job::RenderClips(items) => pending_clips.extend(items),
                            Job::RenderLineups(ids) => pending_lineups.extend(ids),
                            Job::Faceit => (last_faceit, faceit_dirty) = (None, true),
                            Job::Import(files) => self.forget(&files),
                            Job::Resume => (held, lineups_held) = (false, false),
                            Job::Premier => premier_next = Some(Instant::now()),
                            Job::FilmNow => (film_now, pressed) = (true, true),
                            Job::Now => {}
                        }
                        first = true;
                    }
                    if first {
                        continue;
                    }
                    held |= self.run_batch(&settings, me, Batch::Lineups(None), Some(seen));
                }
            } else if imported {
                self.set("idle", "Up to date", 0, 0);
            }
            lineups_held |= held;
            // Then, when there's time, what newer versions add to older matches' pages (each fight's
            // aim and movement): half a minute after each round of filming, so filming isn't held up.
            if !held && !waiting && pending_render.is_empty() && pending_clips.is_empty() && pending_lineups.is_empty() && !system::cs2_running() {
                let (rebuilt, _) = self.backfill_details(&settings, me, true, Duration::from_secs(30));
                if rebuilt {
                    self.library_changed();
                }
            }
            // Storage limits (Settings): oldest clips not in a folder, oldest saved demos.
            let (clips, demos) = crate::clips::enforce(&settings);
            if clips + demos > 0 {
                let _ = ingest::rebuild_index(&settings.library_dir, me);
                self.library_changed();
            }
            // (Re-reading may have run since CS2 didn't open: that's still what's going on.)
            let not_started = self.not_started.borrow().as_ref().map(|(_, why)| why.clone());
            if let Some(why) = not_started {
                self.set("waiting", why, 0, 0);
            } else if self.status.lock().unwrap().state != "error" {
                self.set("idle", "Up to date", 0, 0);
            }
            match jobs.recv_timeout(POLL) {
                Ok(Job::Render(ids)) => pending_render.extend(ids),
                Ok(Job::RenderClips(items)) => pending_clips.extend(items),
                Ok(Job::Faceit) => (last_faceit, faceit_dirty) = (None, true),
                Ok(Job::Import(files)) => self.forget(&files),
                Ok(Job::RenderLineups(ids)) => pending_lineups.extend(ids),
                Ok(Job::Resume) => (held, lineups_held) = (false, false),
                Ok(Job::Premier) => premier_next = Some(Instant::now()),
                Ok(Job::FilmNow) => (film_now, pressed) = (true, true),
                Err(RecvTimeoutError::Disconnected) => return,
                _ => {}
            }
        }
    }

    /// Builds missing (or stale) match-page details for matches whose demo is still on disk, newest
    /// first, for up to `budget`; stops when CS2 opens or Get demos starts. `extra`: also those
    /// only missing what newer versions add (`details::outdated`). Returns whether any were built
    /// (benchmarks are refreshed then) and whether some are still left.
    fn backfill_details(&self, settings: &Settings, me: u64, extra: bool, budget: Duration) -> (bool, bool) {
        let lib = &settings.library_dir;
        let Ok(index) = std::fs::read_to_string(lib.join("index.json")).map_err(anyhow::Error::from).and_then(|t| Ok(serde_json::from_str::<Index>(&t)?))
        else {
            return (false, false);
        };
        // Matches whose demo couldn't be read for this version: skipped until an update changes
        // how matches are read, or the demo file changes (downloaded again).
        let mut failed = DetailsFailed::load(lib);
        let mut todo: Vec<(i64, String, PathBuf)> = index
            .matches
            .iter()
            .filter(|m| if extra { cs2hl_core::details::outdated(lib, &m.id) } else { cs2hl_core::details::stale(lib, &m.id) })
            .filter_map(|m| {
                let entry: MatchEntry = serde_json::from_str(&std::fs::read_to_string(lib.join("matches").join(format!("{}.json", m.id))).ok()?).ok()?;
                let demo = PathBuf::from(&entry.demo_path);
                // No demo (deleted by the storage limit): nothing to build from.
                let size = std::fs::metadata(&demo).ok()?.len();
                (!failed.skip(&m.id, size)).then_some((m.played_ts, m.id.clone(), demo))
            })
            .collect();
        if todo.is_empty() {
            self.reread_done.set(0);
            return (false, false);
        }
        todo.sort_by_key(|(ts, _, _)| std::cmp::Reverse(*ts));
        let done_before = self.reread_done.get();
        let total = done_before + todo.len();
        let started = Instant::now();
        let mut built = 0;
        let mut left = false;
        for (i, (_, id, demo_path)) in todo.into_iter().enumerate() {
            if started.elapsed() > budget || system::cs2_running() || crate::demos::downloading(&self.app) {
                left = true;
                break;
            }
            self.set("details", format!("Re-reading match {} of {total}", done_before + i + 1), done_before + i, total);
            let result = cs2hl_core::demo_io::read_demo(&demo_path).and_then(|demo| {
                let m = cs2hl_core::model::load_match(&demo)?;
                let a = cs2hl_core::analysis::analyze(&m);
                cs2hl_core::details::write(lib, &id, &demo, &m, &a, me)
            });
            match result {
                Ok(()) => built += 1,
                Err(e) => {
                    vlog!("details {id}: {e:#} (skipped from now on, until an update or a new copy of the demo)");
                    failed.add(&id, std::fs::metadata(&demo_path).map(|m| m.len()).unwrap_or(0));
                    failed.save(lib);
                }
            }
            self.reread_done.set(done_before + i + 1);
        }
        if !left {
            self.reread_done.set(0);
        }
        if built > 0 {
            let _ = cs2hl_core::details::write_benchmarks(lib, Some(me));
            let _ = batch::migrate_lineup_clips(lib);
        }
        (built > 0, left && built > 0)
    }

    /// Matches analyzed with older highlight rules ([`HIGHLIGHT_RULES`]): analyzed again from their
    /// demo, newest first, a minute at a time. Clips that still show the same are kept; one whose
    /// moment changed (a kill after the round ended now inside it) is filmed again. Returns
    /// whether any were updated, and whether more are left.
    fn update_highlights(&self, settings: &Settings, me: u64) -> (bool, bool) {
        let lib = &settings.library_dir;
        let Ok(index) = std::fs::read_to_string(lib.join("index.json")).map_err(anyhow::Error::from).and_then(|t| Ok(serde_json::from_str::<Index>(&t)?))
        else {
            return (false, false);
        };
        let mut todo: Vec<(i64, PathBuf, PathBuf)> = index
            .matches
            .iter()
            .filter_map(|m| {
                let file = lib.join("matches").join(format!("{}.json", m.id));
                let entry: MatchEntry = serde_json::from_str(&std::fs::read_to_string(&file).ok()?).ok()?;
                let demo = PathBuf::from(&entry.demo_path);
                (entry.rules < HIGHLIGHT_RULES && demo.exists()).then_some((m.played_ts, file, demo))
            })
            .collect();
        if todo.is_empty() {
            self.rules_done.set(0);
            return (false, false);
        }
        todo.sort_by_key(|(ts, _, _)| std::cmp::Reverse(*ts));
        let done_before = self.rules_done.get();
        let (total, policy, started) = (done_before + todo.len(), settings.clip_policy(), Instant::now());
        let (mut done, mut left) = (0, false);
        for (i, (_, file, demo)) in todo.into_iter().enumerate() {
            if started.elapsed() > Duration::from_secs(60) || system::cs2_running() || crate::demos::downloading(&self.app) {
                left = true;
                break;
            }
            self.set("details", format!("Updating highlights: match {} of {total}", done_before + i + 1), done_before + i, total);
            self.rules_done.set(done_before + i + 1);
            match ingest::add_demo(lib, &demo, me, &policy, true) {
                Ok(Added::Added { .. }) => done += 1,
                other => {
                    // Couldn't (an unreadable demo, or you're not in it): don't try again until
                    // the next change to the rules.
                    if let Err(e) = &other {
                        vlog!("highlights {}: {e:#}", file.display());
                    }
                    if let Some(mut entry) = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<MatchEntry>(&t).ok()) {
                        entry.rules = HIGHLIGHT_RULES;
                        let _ = std::fs::write(&file, serde_json::to_string_pretty(&entry).unwrap_or_default());
                    }
                }
            }
        }
        if !left {
            self.rules_done.set(0);
        }
        if done > 0 {
            let _ = ingest::rebuild_index(lib, me);
        }
        (done > 0, left && done > 0)
    }

    /// Names the user may go by on FACEIT: the one set in Settings, the names they played under
    /// in FACEIT demos (FACEIT servers use the FACEIT nickname), and their Steam name.
    /// Refreshes `faceit.json`; returns whether it changed. Light refreshes (while CS2 is open)
    /// skip reading the library for nickname hints once the account is known.
    fn refresh_faceit(&self, settings: &Settings, me: u64, light: bool) -> bool {
        refresh_faceit(settings, me, light, false).0
    }

    fn map_icons(&self, settings: &Settings) {
        let lib = &settings.library_dir;
        let mut maps: Vec<String> = std::fs::read_to_string(lib.join("index.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Index>(&t).ok())
            .map(|i| i.matches.into_iter().map(|m| m.map).collect())
            .unwrap_or_default();
        maps.extend(Faceit::load(lib).into_iter().flat_map(|f| f.matches.into_iter().map(|m| m.map)));
        maps.sort();
        maps.dedup();
        mapicons::ensure(lib, &maps);
        mapicons::ensure_weapons(lib);
        mapicons::ensure_radars(lib, &maps);
        mapicons::ensure_shots(lib, &maps);
    }

    /// New demo files in the watched folders, newest first, skipping ones still downloading.
    fn new_demos(&self, settings: &Settings) -> Vec<(PathBuf, String)> {
        let mut found = vec![];
        // Demos saved from Veloxify's FACEIT window land in its own folder.
        for dir in settings.watch_dirs.iter().cloned().chain([crate::demos::demos_dir()]) {
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            for e in entries.flatten() {
                let p = e.path();
                let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
                if !DEMO_EXTS.iter().any(|x| name.ends_with(x)) {
                    continue;
                }
                let Ok(meta) = e.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
                let key = format!("{}|{}|{}", p.display(), meta.len(), mtime);
                if !self.seen.files.contains(&key) {
                    found.push((p, key, mtime));
                }
            }
        }
        found.sort_by_key(|(_, _, m)| std::cmp::Reverse(*m));
        // A file whose size is still changing is mid-download.
        std::thread::sleep(Duration::from_secs(2));
        found
            .into_iter()
            .filter(|(p, key, _)| std::fs::metadata(p).map(|m| key.contains(&format!("|{}|", m.len()))).unwrap_or(false))
            .map(|(p, key, _)| (p, key))
            .collect()
    }

    /// After an update, demos whose last import couldn't read them (`import.log`) are looked at
    /// again. Once per version (`demos_retried` keeps it).
    fn retry_unreadable_demos(&mut self) {
        let marker = data_dir().join("demos_retried");
        let version = env!("CARGO_PKG_VERSION");
        if std::fs::read_to_string(&marker).is_ok_and(|v| v.trim() == version) {
            return;
        }
        let unreadable: Vec<String> = import_results().into_iter().filter(|(_, why)| unreadable(why)).map(|(name, _)| name).collect();
        if !unreadable.is_empty() {
            vlog!("{} demo{} the last version couldn't read: analyzing again", unreadable.len(), if unreadable.len() == 1 { "" } else { "s" });
            self.forget(&unreadable);
        }
        let _ = std::fs::write(&marker, version);
    }

    /// Lets these demo files (names in the demos folder) be imported again.
    fn forget(&mut self, files: &[String]) {
        let before = self.seen.files.len();
        self.seen.files.retain(|k| {
            let path = k.split('|').next().unwrap_or_default();
            let name = Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            !files.contains(&name)
        });
        self.failed.retain(|k, _| !files.iter().any(|f| k.contains(f.as_str())));
        if self.seen.files.len() != before {
            self.seen.save();
        }
    }

    fn import(&mut self, settings: &Settings, me: u64) -> bool {
        let demos = self.new_demos(settings);
        if demos.is_empty() {
            return false;
        }
        let policy = settings.clip_policy();
        let total = demos.len();
        let mut added = 0;
        for (i, (path, key)) in demos.into_iter().enumerate() {
            if system::cs2_running() {
                break; // the user started playing: stop and pick up later
            }
            self.set("importing", format!("Analyzing match {} of {}", i + 1, total), i, total);
            match ingest::add_demo(&settings.library_dir, &path, me, &policy, false) {
                Ok(Added::Added { .. }) => added += 1,
                Ok(Added::Skipped { reason, .. }) => log_import(&path, &format!("skipped: {reason}")),
                Ok(Added::Cached { .. }) => {}
                Err(e) => {
                    // Often passing (a file busy for a moment): try again on a later pass.
                    let tries = self.failed.entry(key.clone()).or_default();
                    *tries += 1;
                    log_import(&path, &format!("failed (try {tries} of {IMPORT_TRIES}): {e:#}"));
                    if *tries < IMPORT_TRIES {
                        continue;
                    }
                }
            }
            self.failed.remove(&key);
            self.seen.files.insert(key);
            self.seen.save();
            if added > 0 && (added % 5 == 0) {
                let _ = ingest::rebuild_index(&settings.library_dir, me);
                self.library_changed();
            }
        }
        if added > 0 {
            let _ = ingest::rebuild_index(&settings.library_dir, me);
            self.library_changed();
        }
        added > 0
    }

    /// Whether filming may start: not while CS2 isn't drawing or didn't open last time (asked
    /// again before each kind, so one that couldn't open CS2 ends the round).
    fn can_film(&self) -> bool {
        self.not_drawing.get().is_none() && self.not_started.borrow().is_none()
    }

    /// Films clips; true when filming was stopped before the end.
    fn render(&self, settings: &Settings, me: u64, scope: Scope) -> bool {
        self.run_batch(settings, me, Batch::Clips(scope), None)
    }

    fn render_lineups(&self, settings: &Settings, me: u64, ids: Option<Vec<String>>) -> bool {
        self.run_batch(settings, me, Batch::Lineups(ids), None)
    }

    /// After filming on its own: your latest session all filmed (and not said yet) gets a
    /// notification. Kept across restarts in `session_ready` in the data folder.
    fn latest_session_ready(&self, lib: &Path) {
        let Some((key, matches)) = latest_session_ready_key(lib) else { return };
        let marker = data_dir().join("session_ready");
        if std::fs::read_to_string(&marker).is_ok_and(|k| k == key) {
            return;
        }
        let _ = std::fs::write(&marker, &key);
        vlog!("your latest session's highlights are all filmed ({matches} matches)");
        self.notify("Your highlights are ready", &format!("Every highlight from your latest session ({matches} match{}) is filmed.", if matches == 1 { "" } else { "es" }));
    }

    /// Films one batch; true when it was stopped before the end (Stop rendering, CS2 or a FACEIT
    /// match wanted). With `give_way` (what [`ASKED`] was when it was planned), it stops quietly
    /// between two videos once something's asked for or demos start downloading, and isn't held.
    fn run_batch(&self, settings: &Settings, me: u64, what: Batch, give_way: Option<u64>) -> bool {
        let lib = settings.library_dir.clone();
        if !lib.join("index.json").exists() {
            return false;
        }
        let empty = match &what {
            Batch::Clips(scope) => batch::plan(&lib, scope).map_or(true, |p| p.is_empty()),
            Batch::Lineups(ids) => batch::plan_lineups(&lib, ids.as_deref(), &settings.lineup_plan()).is_empty(),
        };
        if empty {
            return false;
        }
        let kind = match &what {
            Batch::Lineups(_) => "lineups",
            Batch::Clips(Scope::Items(items)) if items.iter().all(|(_, id)| id.contains("-ll-")) => "lowlights",
            Batch::Clips(Scope::Items(items)) if items.iter().any(|(_, id)| id.contains("-ll-")) => "clips",
            Batch::Clips(_) => "highlights",
        };
        let noun = kind_noun(kind);
        let auto_batch = matches!(&what, Batch::Clips(Scope::Recent));
        let profile = match Profile::load(&settings.profile) {
            Ok(p) => p,
            Err(e) => {
                self.set("error", format!("Render profile: {e}"), 0, 0);
                return false;
            }
        };
        // A FACEIT match found means you're about to need CS2: don't start, and stop if one comes
        // up while rendering (checked every 15 s), so CS2 is free before you hit Connect.
        let player_id = Faceit::load(&lib).map(|f| f.player_id).filter(|p| !p.is_empty());
        if let Some(pid) = &player_id {
            if faceit::in_match(pid) == Some(true) {
                self.set("waiting", "FACEIT match in progress; clips after it", 0, 0);
                return false;
            }
        }
        let work = data_dir().join("work");
        self.abort.store(false, Ordering::SeqCst);
        let rendering = Arc::new(AtomicBool::new(true));
        let match_found = Arc::new(AtomicBool::new(false));
        let gave_way = Arc::new(AtomicBool::new(false));
        if player_id.is_some() || give_way.is_some() {
            let (rendering, match_found, gave_way, abort, app) = (rendering.clone(), match_found.clone(), gave_way.clone(), self.abort.clone(), self.app.clone());
            std::thread::spawn(move || {
                let mut secs = 0u32;
                while rendering.load(Ordering::SeqCst) {
                    if give_way.is_some_and(|seen| ASKED.load(Ordering::SeqCst) != seen) || (give_way.is_some() && crate::demos::downloading(&app)) {
                        gave_way.store(true, Ordering::SeqCst);
                        abort.store(true, Ordering::SeqCst);
                        return;
                    }
                    if secs % 15 == 0 {
                        if let Some(pid) = &player_id {
                            if faceit::in_match(pid) == Some(true) {
                                match_found.store(true, Ordering::SeqCst);
                                abort.store(true, Ordering::SeqCst);
                                return;
                            }
                        }
                    }
                    secs += 1;
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
        }
        // The watchdog: no progress for FILM_STALL stops the batch (and closes Veloxify's own CS2
        // if it won't stop), so a hung recording can't hold filming up for days.
        let progress = Arc::new(Mutex::new(Instant::now()));
        let hung = Arc::new(AtomicBool::new(false));
        {
            let (rendering, progress, hung, abort) = (rendering.clone(), progress.clone(), hung.clone(), self.abort.clone());
            std::thread::spawn(move || {
                while rendering.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_secs(5));
                    if progress.lock().unwrap().elapsed() < FILM_STALL || hung.load(Ordering::SeqCst) {
                        continue;
                    }
                    vlog!("filming: no progress for {} min; stopping it", FILM_STALL.as_secs() / 60);
                    hung.store(true, Ordering::SeqCst);
                    abort.store(true, Ordering::SeqCst);
                    // Stuck somewhere that doesn't look at Stop: close the hidden CS2 it waits on.
                    let until = Instant::now() + Duration::from_secs(90);
                    while rendering.load(Ordering::SeqCst) && Instant::now() < until {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    if rendering.load(Ordering::SeqCst) {
                        if let Some(pid) = cs2hl_render::session::cs2_pid() {
                            vlog!("filming: still stuck; closing Veloxify's CS2");
                            let mut c = std::process::Command::new("taskkill");
                            c.args(["/F", "/PID", &pid.to_string()]);
                            #[cfg(windows)]
                            {
                                use std::os::windows::process::CommandExt;
                                c.creation_flags(0x0800_0000);
                            }
                            let _ = c.output();
                        }
                    }
                }
            });
        }
        let mut total = 0;
        let mut done = 0;
        let mut made = 0;
        let mut stopped = false;
        let abort = self.abort.clone();
        {
            let mut s = self.status.lock().unwrap();
            s.kind = kind.into();
            s.more = 0;
        }
        let mut on = |e: Event| {
            *progress.lock().unwrap() = Instant::now();
            match e {
            Event::Plan { total: t, more } => {
                total = t;
                self.status.lock().unwrap().more = more;
                self.set("rendering", format!("Filming {t} {noun}"), 0, t);
                // Your session's highlights get a heads-up; the rest run quietly or were asked for
                // (filming on its own says when your latest session is ready instead).
                if kind == "highlights" && !auto_batch {
                    self.notify(
                        "Rendering your highlights",
                        &format!(
                            "{t} clip{} from your session. CS2 runs hidden for a few minutes; \"Stop rendering\" in the tray hands it back.",
                            if t == 1 { "" } else { "s" }
                        ),
                    );
                }
            }
            Event::Filming { title } => self.set("rendering", format!("Filming {title}"), done, total),
            Event::Rendered { title, .. } => {
                done += 1;
                made += 1;
                self.set("rendering", format!("Rendered {title}"), done, total);
                self.library_changed();
            }
            Event::Failed { title, error, .. } => {
                done += 1;
                vlog!("render {title}: {error}");
                self.library_changed();
            }
            Event::Done { rendered, minutes } => {
                vlog!("{noun}: done, {rendered} made in {minutes:.1} min");
                if rendered > 0 && kind == "highlights" && !auto_batch {
                    self.notify("Your highlights are ready", &format!("{rendered} new highlight{} from your session", if rendered == 1 { "" } else { "s" }));
                }
            }
            Event::Stopped { rendered, wants_cs2 } => {
                if hung.load(Ordering::SeqCst) {
                    vlog!("{noun}: {rendered} made, then stopped: it hung");
                    return;
                }
                if gave_way.load(Ordering::SeqCst) {
                    vlog!("{noun}: {rendered} made, then made way for what's wanted first (new matches, clips)");
                    return;
                }
                stopped = true;
                vlog!("{noun}: stopped after {rendered} (CS2 wanted: {wants_cs2}, FACEIT match: {})", match_found.load(Ordering::SeqCst));
                // Veloxify never starts CS2 for you (it could be left running with nobody there):
                // it closes its own and you start CS2 from Steam as usual.
                let left = total.saturating_sub(rendered);
                let wants_cs2 = wants_cs2 || match_found.load(Ordering::SeqCst);
                self.notify(
                    if match_found.load(Ordering::SeqCst) { "FACEIT match found: CS2 is free" } else if wants_cs2 { "CS2 is free" } else { "Rendering stopped" },
                    &format!(
                        "{}{rendered} clip{} done; {left} more after your next game.",
                        if wants_cs2 { "Veloxify closed its CS2; start CS2 from Steam. " } else { "" },
                        if rendered == 1 { "" } else { "s" }
                    ),
                );
            }
            Event::Log(s) => vlog!("  {s}"),
            }
        };
        let result = match what {
            Batch::Clips(scope) => {
                let limit = matches!(scope, Scope::Recent).then_some(AUTO_FILM_BATCH);
                batch::render(&lib, me, profile, &work, scope, limit, abort, &mut on)
            }
            Batch::Lineups(ids) => {
                let limit = if ids.is_some() { usize::MAX } else { LINEUPS_PER_RUN };
                batch::render_lineups(&lib, me, profile, &work, ids, &settings.lineup_plan(), limit, abort, &mut on)
            }
        };
        rendering.store(false, Ordering::SeqCst);
        if gave_way.load(Ordering::SeqCst) || hung.load(Ordering::SeqCst) {
            self.abort.store(false, Ordering::SeqCst);
        }
        // How this filming went, kept for Match history ("last filming") and the log.
        let outcome = match &result {
            _ if hung.load(Ordering::SeqCst) => "hung",
            Err(e) if e.downcast_ref::<cs2hl_render::session::NotDrawing>().is_some() => "not_drawing",
            Err(_) => "error",
            Ok(_) if stopped => "stopped",
            Ok(_) if gave_way.load(Ordering::SeqCst) => "gave_way",
            Ok(_) => "done",
        };
        let message = match &result {
            Err(e) => format!("{e:#}"),
            Ok(_) => String::new(),
        };
        write_film_health(kind, outcome, made, total, &message);
        if auto_batch && made > 0 {
            self.latest_session_ready(&lib);
        }
        // A hang is stopped and tried again later, like CS2 not opening.
        let result = if hung.load(Ordering::SeqCst) && result.is_ok() { Err(anyhow::anyhow!("filming hung (no progress for {} min)", FILM_STALL.as_secs() / 60)) } else { result };
        match result {
            Err(e) if e.downcast_ref::<cs2hl_render::session::NotDrawing>().is_some() => {
                vlog!("{noun}: {e}");
                self.not_drawing.set(Some(Instant::now()));
                self.set("waiting", e.to_string(), 0, 0);
            }
            // CS2 didn't open, crashed, or filming stopped on an error: trying again at once would
            // only start CS2 again and again, so wait a while.
            Err(e) => {
                vlog!("{noun}: {e:#}");
                let at = chrono::Local::now() + chrono::TimeDelta::seconds(NOT_STARTED_WAIT.as_secs() as i64);
                let crashed = e.downcast_ref::<cs2hl_render::session::NotStarted>().is_some() || e.downcast_ref::<cs2hl_render::session::Cs2Crashed>().is_some();
                let why = if crashed { format!("{e}") } else { format!("Filming stopped: {e:#}") };
                let why = format!("{why}. Filming tries again at {}", at.format("%-I:%M %p"));
                *self.not_started.borrow_mut() = Some((Instant::now(), why.clone()));
                self.set("waiting", why, done, total);
            }
            Ok(_) => {}
        }
        stopped
    }
}

/// The latest filming's outcome (film_health.json in the data folder): when, what, how it ended
/// ("done", "stopped", "gave_way", "hung", "not_drawing", "error"), clips made of those planned,
/// and why it stopped.
fn write_film_health(kind: &str, outcome: &str, made: usize, planned: usize, message: &str) {
    let v = serde_json::json!({ "at": now_s(), "kind": kind, "outcome": outcome, "made": made, "planned": planned, "message": message });
    let _ = std::fs::write(data_dir().join("film_health.json"), v.to_string());
}

/// What [`write_film_health`] last wrote (null if nothing has been filmed yet).
pub fn film_health() -> serde_json::Value {
    std::fs::read_to_string(data_dir().join("film_health.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(serde_json::Value::Null)
}

/// Tells you (once per session) when your latest session's highlights are all filmed.
fn latest_session_ready_key(lib: &Path) -> Option<(String, usize)> {
    let index: Index = serde_json::from_str(&std::fs::read_to_string(lib.join("index.json")).ok()?).ok()?;
    let session = index.days.last()?.sessions.last()?;
    if !batch::plan(lib, &Scope::LatestSession).ok()?.is_empty() {
        return None;
    }
    let clips = session.match_ids.len();
    Some((session.match_ids.join(","), clips))
}

pub fn library_file(lib: &Path, rel: &str) -> Option<PathBuf> {
    // Only files inside the library, addressed by their library-relative path.
    let p = lib.join(rel);
    let canon = p.canonicalize().ok()?;
    canon.starts_with(lib.canonicalize().ok()?).then_some(canon)
}

/// Matches whose details couldn't be built (`details_failed.json`): id -> the details version and
/// the demo's size when it failed. Retried after an update (a new version) or a new demo file.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct DetailsFailed(std::collections::BTreeMap<String, (u32, u64)>);

impl DetailsFailed {
    fn load(lib: &Path) -> Self {
        std::fs::read_to_string(lib.join("details_failed.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    fn save(&self, lib: &Path) {
        let _ = std::fs::write(lib.join("details_failed.json"), serde_json::to_string(self).unwrap_or_default());
    }
    fn skip(&self, id: &str, demo_size: u64) -> bool {
        self.0.get(id).is_some_and(|&(v, size)| v == cs2hl_core::details::VERSION && size == demo_size)
    }
    fn add(&mut self, id: &str, demo_size: u64) {
        self.0.insert(id.to_string(), (cs2hl_core::details::VERSION, demo_size));
    }
}

/// The latest session's worst lowlights still without a clip: (match id, lowlight id).
fn latest_lowlights(lib: &Path, per_match: usize) -> Vec<(String, String)> {
    let Some(index) = std::fs::read_to_string(lib.join("index.json")).ok().and_then(|t| serde_json::from_str::<Index>(&t).ok()) else {
        return vec![];
    };
    let curation = cs2hl_core::curation::Curation::load(lib);
    let ids = index.days.last().and_then(|d| d.sessions.last()).map(|s| s.match_ids.clone()).unwrap_or_default();
    let mut out = vec![];
    for id in ids {
        let Some(m) = std::fs::read_to_string(lib.join("matches").join(format!("{id}.json"))).ok().and_then(|t| serde_json::from_str::<MatchEntry>(&t).ok())
        else {
            continue;
        };
        // Lowlights are stored worst first.
        out.extend(
            m.lowlights
                .iter()
                .filter(|l| !curation.deleted.contains(&l.id))
                .take(per_match)
                .filter(|l| l.clip.is_none() && l.render_error.is_none())
                .map(|l| (id.clone(), l.id.clone())),
        );
    }
    out
}

/// Why each demo file wasn't imported (file name -> the last reason in `import.log`). Only
/// skips and failures are logged, so a demo imported since may still be listed.
fn import_results() -> std::collections::BTreeMap<String, String> {
    parse_import_log(&std::fs::read_to_string(data_dir().join("import.log")).unwrap_or_default())
}

fn parse_import_log(text: &str) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for line in text.lines() {
        // "2026-12-01 00:17:43 <path>/1-<match>-1-1.dem.zst: skipped: demo parse failed: EntityNotFound"
        let Some(rest) = line.get(20..) else { continue };
        let Some(at) = DEMO_EXTS.iter().filter_map(|x| rest.find(&format!("{x}: ")).map(|i| i + x.len())).min() else { continue };
        let name = Path::new(&rest[..at]).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        out.insert(name, rest[at + 2..].to_string());
    }
    out
}

/// A reason in `import.log` that means the demo couldn't be read (a newer parser may read it).
fn unreadable(why: &str) -> bool {
    why.contains("demo parse failed") || why.contains("failed (try")
}

/// Where Match history's three steps stand: the demo files in Veloxify's demos folder (the app
/// matches them to FACEIT matches by name), why any couldn't be analyzed, and the highlights still
/// to film (matches whose demo is still on disk).
pub fn pipeline_info(lib: &Path) -> serde_json::Value {
    let files: Vec<String> = std::fs::read_dir(crate::demos::demos_dir())
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| DEMO_EXTS.iter().any(|x| n.to_lowercase().ends_with(x)))
                .collect()
        })
        .unwrap_or_default();
    let failed: serde_json::Map<String, serde_json::Value> = import_results()
        .into_iter()
        .filter(|(name, why)| unreadable(why) && files.contains(name))
        .map(|(name, why)| (name, serde_json::Value::String(why.trim_start_matches("skipped: ").to_string())))
        .collect();
    let (highlights, matches) = pending_highlights(lib);
    let counts: serde_json::Map<String, serde_json::Value> = matches.iter().map(|(id, n)| (id.clone(), (*n).into())).collect();
    let matches: Vec<&String> = matches.iter().map(|(id, _)| id).collect();
    serde_json::json!({ "files": files, "failed": failed, "highlights": highlights, "highlight_matches": matches, "highlight_counts": counts })
}

/// Each match file's highlights still to film, as last read: (file modified time, the demo's path,
/// highlight ids). Reading every match file takes a while, so each is read again only when it
/// changes.
static PENDING: Mutex<Option<HashMap<String, (std::time::SystemTime, String, Vec<String>)>>> = Mutex::new(None);

/// Highlights still to film (as automatic filming picks them: no clip, no error, not deleted, plus
/// each match's play of the match) in matches whose demo is still on disk: how many, and the
/// matches they're in with how many each, newest first.
fn pending_highlights(lib: &Path) -> (usize, Vec<(String, usize)>) {
    let Some(index) = std::fs::read_to_string(lib.join("index.json")).ok().and_then(|t| serde_json::from_str::<Index>(&t).ok()) else {
        return (0, vec![]);
    };
    let curation = cs2hl_core::curation::Curation::load(lib);
    let mut cache = PENDING.lock().unwrap();
    let cache = cache.get_or_insert_with(HashMap::new);
    let mut ids: Vec<(i64, &str)> = index.matches.iter().map(|m| (m.played_ts, m.id.as_str())).collect();
    ids.sort_by_key(|(ts, _)| std::cmp::Reverse(*ts));
    let (mut total, mut matches) = (0, vec![]);
    for (_, id) in ids {
        let path = lib.join("matches").join(format!("{id}.json"));
        let Ok(mtime) = std::fs::metadata(&path).and_then(|m| m.modified()) else { continue };
        if cache.get(id).is_none_or(|(t, _, _)| *t != mtime) {
            let Some(m) = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<MatchEntry>(&t).ok()) else { continue };
            let mut todo: Vec<String> = m.highlights.iter().filter(|h| h.clip.is_none() && h.render_error.is_none()).map(|h| h.id.clone()).collect();
            if let Some(p) = m.potm.as_ref().filter(|p| p.clip.is_none() && p.render_error.is_none() && !m.highlights.iter().any(|h| h.id == p.id)) {
                todo.push(p.id.clone());
            }
            cache.insert(id.to_string(), (mtime, m.demo_path.clone(), todo));
        }
        let (_, demo, todo) = &cache[id];
        let n = todo.iter().filter(|h| curation.auto_render(h)).count();
        if n > 0 && Path::new(demo).exists() {
            total += n;
            matches.push((id.to_string(), n));
        }
    }
    (total, matches)
}

/// Why a demo wasn't imported, appended to `import.log` in the app's data folder.
fn log_import(path: &Path, what: &str) {
    use std::io::Write as _;
    vlog!("import {}: {what}", path.display());
    let line = format!("{} {}: {what}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), path.display());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(data_dir().join("import.log")) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Nicknames the user's FACEIT account may have: the one in Settings, the names they played
/// under in their FACEIT demos, their Steam name.
pub fn faceit_names(settings: &Settings, me: u64) -> Vec<String> {
    let lib = &settings.library_dir;
    let mut names = vec![settings.faceit_nickname.trim().to_string()];
    let index: Option<Index> = std::fs::read_to_string(lib.join("index.json")).ok().and_then(|t| serde_json::from_str(&t).ok());
    if let Some(index) = index {
        let me_s = me.to_string();
        for m in index.matches.iter().rev().filter(|m| m.source == "faceit").take(10) {
            let entry: Option<MatchEntry> =
                std::fs::read_to_string(lib.join("matches").join(format!("{}.json", m.id))).ok().and_then(|t| serde_json::from_str(&t).ok());
            if let Some(p) = entry.as_ref().and_then(|e| e.players.iter().find(|p| p.steamid == me_s)) {
                names.push(p.name.clone());
            }
        }
        names.push(index.me_name);
    }
    names.extend(system::steam_persona_name());
    let mut seen = std::collections::HashSet::new();
    names.retain(|n| !n.trim().is_empty() && seen.insert(n.to_lowercase()));
    names
}

/// Refreshes `faceit.json`: whether it changed, and why there's no account (if there isn't).
/// `asked` (Refresh in Settings): the answer is always saved, so the app hears back.
pub fn refresh_faceit(settings: &Settings, me: u64, light: bool, asked: bool) -> (bool, Option<String>) {
    let lib = &settings.library_dir;
    let known = Faceit::load(lib).is_some_and(|f| f.steamid == me.to_string() && !f.player_id.is_empty());
    let names = if light && known { vec![settings.faceit_nickname.clone()] } else { faceit_names(settings, me) };
    match faceit::refresh(lib, me, &names, light) {
        Ok((_, changed)) => (changed || asked, None),
        Err(e) => {
            vlog!("faceit: {e:#}");
            // Keep what we had through network hiccups; otherwise tell the app why it's empty.
            let same = Faceit::load(lib).is_some_and(|f| f.steamid == me.to_string() && f.error.as_deref() == Some(e.to_string().as_str()));
            if known || (same && !asked) {
                return (asked, Some(e.to_string()));
            }
            let f = Faceit { steamid: me.to_string(), fetched_at: chrono::Utc::now().timestamp(), error: Some(e.to_string()), ..Default::default() };
            let _ = f.save(lib);
            (true, Some(e.to_string()))
        }
    }
}

#[cfg(test)]
mod import_log_tests {
    #[test]
    fn reads_the_last_reason_per_demo() {
        let log = r"2026-11-13 03:23:58 C:\Users\x\AppData\Local\Veloxify\demos\1-4e4b5c33-2f07-1-1.dem.zst: skipped: demo parse failed: VectorResizeFailure
2026-11-13 04:26:49 C:\demos\match730_003853561378002436175_0709661758_404.dem.bz2: failed (try 1 of 3): busy
2026-12-01 00:17:43 C:\Users\x\AppData\Local\Veloxify\demos\1-4e4b5c33-2f07-1-1.dem.zst: skipped: demo parse failed: EntityNotFound
2026-12-01 00:17:44 C:\demos\old.dem: skipped: not a competitive match
short line
";
        let r = super::parse_import_log(log);
        assert_eq!(r["1-4e4b5c33-2f07-1-1.dem.zst"], "skipped: demo parse failed: EntityNotFound");
        assert_eq!(r["match730_003853561378002436175_0709661758_404.dem.bz2"], "failed (try 1 of 3): busy");
        assert_eq!(r["old.dem"], "skipped: not a competitive match");
        assert!(super::unreadable(&r["1-4e4b5c33-2f07-1-1.dem.zst"]));
        assert!(!super::unreadable(&r["old.dem"]));
    }
}
