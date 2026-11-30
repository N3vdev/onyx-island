//! The island window, its UI-thread state machine, and the render thread.
mod file_converter;
mod gestures;

use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::Instant;

use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use islet_audio::{Loopback, VolumeHandle};
use islet_core::config::{IdleGlance, IdleStyle, MonitorChoice};
use islet_core::island::{
    reduce, AgentCard, AgentState, AlertLevel, ContentSnapshot, DictationCard,
    DictationPhase, Effect, IslandEvent, IslandState, LayoutTarget, MediaCard, NotificationCard,
    TimerKind,
};
use islet_core::media::{
    expanded_action_at, expanded_hover_at, scrub_fraction, volume_fraction, BarLevels, MediaAction,
    MediaHover, Timeline,
};
use islet_core::music::MusicFilter;
use islet_core::widgets::{self, WidgetHover};
use islet_core::{Config, Rect};
use islet_media::{MediaCommand, MediaInfo, MediaService};
use islet_render::{HitRegion, Renderer, RendererConfig};

use crate::dictation::{self, AiDownload, DictationHandle, UiUpdate};
use crate::occlusion;
use islet_core::handoff::{PREVIEW_ATTACH, PREVIEW_DEPARTED, PREVIEW_DETACH};
use windows::core::{s, w, Result as WinResult, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, GetMonitorInfoW, MonitorFromPoint,
    MonitorFromWindow, ScreenToClient, SetWindowRgn, HMONITOR, HRGN, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, RGN_OR,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE,
    TRACKMOUSEEVENT, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_F9, VK_LWIN, VK_MENU, VK_RWIN,
};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, SHQueryUserNotificationState, ShellExecuteW, ABM_NEW, ABM_REMOVE,
    ABN_FULLSCREENAPP, APPBARDATA, QUNS_APP, QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, DefWindowProcW, EnumWindows, GetCursorPos, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, KillTimer, PostMessageW,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWLP_USERDATA,
    GWL_EXSTYLE, HTCLIENT, HTTRANSPARENT, HWND_TOPMOST, MA_ACTIVATE, MA_NOACTIVATE, SWP_NOACTIVATE,
    SWP_NOOWNERZORDER, SWP_NOZORDER, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE,
    SW_SHOWNORMAL, WINDOWPOS, WM_APP, WM_APPCOMMAND, WM_CAPTURECHANGED, WM_CHAR, WM_DISPLAYCHANGE, WM_DPICHANGED,
    WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_HOTKEY, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_SETTINGCHANGE, WM_TIMER, WM_WINDOWPOSCHANGING,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, IsWindow, IsZoomed, RemovePropW, SetPropW, GA_ROOT, GWL_STYLE,
    HWND_NOTOPMOST, WS_CAPTION, WS_THICKFRAME,
};

/// Room for the expanded player plus the second player's bubble beside it.
pub const WINDOW_LOGICAL_WIDTH: f32 = 720.0;

const TIMER_HOVER_EXPAND: usize = 1;
const TIMER_HOVER_COLLAPSE: usize = 2;
const TIMER_DONE_EXPIRY: usize = 3;
const TIMER_POLL: usize = 4;
const TIMER_DEMO: usize = 5;
const TIMER_MEDIA_PAUSED: usize = 6;
const TIMER_OCCLUSION: usize = 7;
const TIMER_PREVIEW_HANDOFF: usize = 8;
const TIMER_EMPTY_CHECK: usize = 9;
const TIMER_MEDIA_CONDENSE: usize = 10;
const TIMER_STATS: usize = 11;
const TIMER_CLOCK: usize = 12;
const TIMER_RESUME: usize = 13;
const TIMER_GESTURE: usize = 14;
const TIMER_INTRO: usize = 15;
/// The sleepy eyes shown as the night light comes on.
const TIMER_NIGHT_GREETING: usize = 16;
/// Shows the island to screen capture again after a lens press, if the lens
/// has not reported by then.
const TIMER_LENS_CAPTURE: usize = 17;
/// The next reminder, or the focus timer's next second.
const TIMER_TASKS: usize = 18;
/// Scrolled lyrics go back to following the song.
const TIMER_LYRICS_FOLLOW: usize = 19;
/// While the island is the lens's toolbar: checks the lens is still running
/// (it can be switched off or crash with its overlay open).
const TIMER_LENS_ALIVE: usize = 21;
/// A one-time code's time on the island is up.
const TIMER_CODE: usize = 22;
/// How long scrolled lyrics stay put.
const LYRICS_FOLLOW_MS: u32 = 4_000;
/// Spotify search runs this long after typing pauses.
const TIMER_SPOTIFY_SEARCH: usize = 20;
const SPOTIFY_SEARCH_PAUSE_MS: u32 = 300;
/// After search is closed with its button, the player it shrinks back to
/// stays open this long though the pointer is now off it.
const SEARCH_CLOSE_GRACE: f64 = 3.0;
/// How long the night light's sleepy eyes stay (their animation's length).
const NIGHT_GREETING_MS: u32 = 5_800;
/// How long the startup greeting stays before the island moves on. Its
/// beats finish by about 2.3 s after the pill appears (islet-render intro).
const INTRO_MS: u32 = 2_900;
/// After this long without a media session, play is sent to the relaunched
/// player's window directly (Spotify reports no session until it plays).
const RESUME_NUDGE_AFTER: std::time::Duration = std::time::Duration::from_secs(4);
/// How long a relaunched player has to show up before resuming is dropped.
const RESUME_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// Full readings while the stats widget is on screen.
const STATS_VISIBLE_MS: u32 = 1_000;
/// CPU only, for the hot-CPU glow, while it is not.
const STATS_BACKGROUND_MS: u32 = 2_000;
/// While an app is behind the island, how often to look again at whether
/// the space under it is empty (tabs open, a title changes). Only runs then.
const EMPTY_CHECK_MS: u32 = 1_500;
/// The ring that must be empty: this much all round the small resting pill,
/// beyond its own edge, in DIPs. Never the opened size.
const EMPTY_MARGIN_DP: f32 = 2.0;
/// The island's own edge (its 1px outline) just outside the pill, skipped:
/// the ring starts beyond it.
const OWN_EDGE_DP: f32 = 1.0;
/// With the hot-CPU halo lit, the island's own glow reaches this far out.
const OWN_GLOW_DP: f32 = 5.0;
/// How far the window region reaches past the pill: its 1 dip outline is
/// centred on the edge and its anti-aliasing adds about a pixel more.
const REGION_EDGE_MARGIN_DP: f32 = 2.0;
/// With the hot-CPU halo lit: its widest stroke (9 dips, centred on the edge)
/// reaches 4.5 dips out, plus anti-aliasing.
const REGION_GLOW_MARGIN_DP: f32 = 6.0;
/// Window moves arrive in bursts (dragging); check what is behind after this.
const OCCLUSION_DEBOUNCE_MS: u32 = 120;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Shell appbar notifications (only `ABN_FULLSCREENAPP` is used).
const WM_APP_APPBAR: u32 = WM_APP + 20;
/// Posted by the render thread when it parks. `WPARAM` is the generation of
/// the last snapshot it applied.
const WM_APP_SETTLED: u32 = WM_APP + 21;
/// Posted by the media thread when now-playing changed.
const WM_APP_MEDIA: u32 = WM_APP + 22;
/// Posted by the WinEvent hooks when any top-level window changed.
const WM_APP_WINDOWS_CHANGED: u32 = WM_APP + 23;
/// Posted by the dictation controller when it queued island updates.
const WM_APP_DICTATION: u32 = WM_APP + 30;
/// The night light turned on (`wparam` 1) or off (0), or Settings asks
/// for a preview of its eyes.
const WM_APP_NIGHT_LIGHT: u32 = islet_core::handoff::NIGHT_LIGHT_GREETING;
/// The night light is on (`wparam` 1) or off (0): the eyes are yellow
/// while it is on.
const WM_APP_NIGHT_STATE: u32 = WM_APP + 32;
/// Extra room around a morphing island's window region for spring overshoot.
const REGION_MORPH_MARGIN_DP: f32 = 12.0;
/// Room round the pill while it is dragged (it stretches with the pull),
/// and while it sinks away after a swipe, still springing back.
const GESTURE_REGION_MARGIN_DP: f32 = 140.0;

/// Anchors are invisible child windows; only the settings root determines
/// whether the live island belongs inside its preview.
fn preview_anchor_visible(anchor: HWND) -> bool {
    if !unsafe { IsWindow(Some(anchor)) }.as_bool() {
        return false;
    }
    let root = unsafe { GetAncestor(anchor, GA_ROOT) };
    if root.is_invalid()
        || unsafe { IsIconic(root) }.as_bool()
        || !unsafe { IsWindowVisible(root) }.as_bool()
    {
        return false;
    }
    let mut cloaked = 0u32;
    unsafe {
        let _ = windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
            root,
            windows::Win32::Graphics::Dwm::DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
    cloaked == 0
}

const DEMO_INTERVAL_MS: u32 = 3_000;
/// Hover reconciliation while the pointer is over the pill. Catches the pill
/// shrinking out from under a stationary cursor, which produces no messages.
const POLL_HOVER_MS: u32 = 100;
/// Monitor re-check for the opt-in "follow cursor" mode.
const POLL_FOLLOW_MS: u32 = 500;

#[derive(Clone, Copy, Debug, PartialEq)]
struct WindowLayout {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    dpi: u32,
    anchor_top: bool,
    /// Logical height of the window. It spans the whole work area at either
    /// edge so the renderer can glide the pill between both edges.
    logical_height: f32,
}

impl WindowLayout {
    /// Same place, size and scale: only the home edge may differ.
    fn same_geometry(&self, other: &Self) -> bool {
        (self.x, self.y, self.width, self.height, self.dpi)
            == (other.x, other.y, other.width, other.height, other.dpi)
            && self.logical_height == other.logical_height
    }
}

/// The window region, in physical pixels. `HTTRANSPARENT` only passes
/// clicks to windows on the same thread, so the region is what makes the
/// area around the pill click-through for other apps.
#[derive(Clone, Copy, Debug, PartialEq)]
enum WindowRegion {
    Empty,
    /// While morphing: a box covering every shape the springs pass through.
    Box(Rect),
    /// Once settled: the pill and bubble shapes, grown by `margin` so the
    /// region's hard pixel steps fall where the pill's anti-aliased edge (or
    /// hot-CPU glow) has already faded out.
    Exact {
        main: Rect,
        main_corner: f32,
        bubble: Option<(Rect, f32)>,
        margin: f32,
    },
}

enum RenderCommand {
    Pull(f32, f32, bool),
    Depart,
    Arrive,
    MediaHover(Option<MediaHover>),
    WidgetHover(Option<WidgetHover>),
    Snapshot {
        target: LayoutTarget,
        content: Box<ContentSnapshot>,
        anchor_top: bool,
        generation: usize,
    },
    Resize {
        width: u32,
        height: u32,
        dpi: f32,
        logical_width: f32,
        logical_height: f32,
    },
    Suspend(bool),
    /// See-through, or black.
    Glass(Option<islet_render::Glass>),
    Stop,
}

struct Demo {
    step: usize,
}

pub struct IslandHost {
    gesture: Option<gestures::Drag>,
    file_drop: Option<crate::file_drop::Registration>,
    converter_job: Option<crate::converter::Worker>,
    converter_tx: Sender<crate::converter::Update>,
    converter_rx: Receiver<crate::converter::Update>,
    converter_generation: u64,
    converter_paths: Vec<std::path::PathBuf>,
    converter_outputs: Vec<std::path::PathBuf>,
    preview: Option<HWND>,
    preview_pending: Option<Option<HWND>>,
    appearance: [f32; 4],
    /// The see-through look, as last sent to the renderer.
    glass: Option<islet_render::Glass>,
    /// The to-do list, its reminders and the focus timer.
    tasks: crate::tasks::Tasks,
    /// The lyrics view is open (the island shows it when opened).
    lyrics_open: bool,
    /// Its lookups, made on first use.
    lyrics: Option<crate::lyrics::Lyrics>,
    /// Pixels the lyrics were scrolled by hand, and for which song.
    lyrics_scroll: Option<f32>,
    lyrics_song: Option<crate::lyrics::Song>,
    hwnd: HWND,
    shared: Arc<RwLock<Config>>,
    state: IslandState,
    hit: Arc<Mutex<HitRegion>>,
    tx: Sender<RenderCommand>,
    thread: Option<JoinHandle<()>>,
    anchor_top: bool,
    hide_in_fullscreen: bool,
    follow_cursor: bool,
    idle_style: IdleStyle,
    fullscreen_hidden: bool,
    tracking_mouse: bool,
    dpi: u32,
    pixel_width: u32,
    pixel_height: u32,
    logical_height: f32,
    last_layout: Option<WindowLayout>,
    /// Layout at the configured edge. The slim bar may sit elsewhere, but
    /// "is a window behind the island?" is always asked about this spot.
    home_layout: Option<WindowLayout>,
    demo: Option<Demo>,
    /// Debug only: with `--demo`, alternate between the top and bottom edges
    /// (set `ISLET_DEMO_DOCK=1`) so the dock animation can be watched
    /// without opening an app window.
    demo_dock: bool,
    poll_interval: Option<u32>,
    appbar: bool,
    generation: usize,
    /// Logical box the region must keep covering until the render thread
    /// confirms it has settled.
    morph_box: Option<Rect>,
    last_target: Option<LayoutTarget>,
    /// Effective edge of the last snapshot, kept separately because a dock
    /// flips edges before the target itself is recomputed.
    last_target_anchor_top: Option<bool>,
    last_sent_anchor_top: Option<bool>,
    /// The pill is between the top and bottom edges; the window is
    /// click-through until it arrives.
    traveling: bool,
    /// Where along the edge the window sits (`IslandState::side`): in the
    /// middle, or at the screen's left or right end.
    window_side: f32,
    /// The pill is sinking into the edge so the window can move to another
    /// corner; snapshots wait until it has.
    relocating: bool,
    region: Option<WindowRegion>,
    bars: Arc<BarLevels>,
    media: Option<MediaService>,
    media_tx: Sender<Vec<MediaInfo>>,
    media_rx: Receiver<Vec<MediaInfo>>,
    /// Active players, first-started first.
    last_media: Vec<MediaInfo>,
    /// App id of the player the user last opened from the bubble. It keeps
    /// the pill after the island collapses (the two swap places) until the
    /// user switches back or that player goes away.
    media_focus: Option<String>,
    /// Last "pointer is on the island" value sent to the media service.
    media_held: bool,
    /// The current left-button press began on a settled island, so its
    /// release may act as a click.
    press_armed: bool,
    dictation: Option<DictationHandle>,
    dictation_tx: Sender<UiUpdate>,
    dictation_rx: Receiver<UiUpdate>,
    /// The AI dictation model is downloading (started from the island).
    ai_downloading: bool,
    night_light: Option<crate::night_light::NightLight>,
    /// Bluetooth earbuds' comings and goings, while that setting is on.
    bluetooth: Option<crate::bluetooth::Bluetooth>,
    /// The playing apps' icons, for the music card's round button.
    source_icons: Option<crate::source_icon::SourceIcons>,
    /// Spotify's Web API, started once Spotify is in use.
    spotify: Option<crate::spotify::Spotify>,
    /// One-time codes from Gmail, while connected and switched on.
    gmail: Option<crate::gmail::Gmail>,
    /// What Gmail shows on the island (codes only, every email, or the
    /// custom choices), and whether it is on at all.
    mail: islet_core::config::MailConfig,
    /// The Spotify setting.
    spotify_enabled: bool,
    /// Until when (island clock) the island does not close for the pointer
    /// leaving: search, closed with its button, shrank from under it.
    collapse_grace_until: Option<f64>,
    /// Whether a Spotify key was saved, once looked at.
    spotify_key_saved: Option<bool>,
    /// The screen-search helper and its shortcut.
    lens: Option<crate::lens::Lens>,
    /// Onyx Drop's server, while it is on.
    onyx_drop: Option<crate::onyx_drop::OnyxDrop>,
    /// Files from the phone in the current run of them (one notice for
    /// a batch), and when the last came.
    drop_batch: Vec<std::path::PathBuf>,
    drop_batch_at: Option<std::time::Instant>,
    loopback: Option<Loopback>,
    volume: Option<VolumeHandle>,
    real_bars: bool,
    color_tint: bool,
    music_filter: MusicFilter,
    scrubbing: bool,
    volume_dragging: bool,
    media_hover: Option<MediaHover>,
    widget_hover: Option<WidgetHover>,
    /// A focus lease acquired only by a calculator click or wheel selection.
    calculator_return_focus: Option<HWND>,
    calculator_accepts_focus: bool,
    widget_scroll: widgets::ScrollGate,
    /// The last song played, shown paused when no player is open.
    remembered: Option<crate::last_music::Remembered>,
    /// The player was relaunched to resume the remembered song: press play
    /// once its session shows up.
    resume_pending: Option<(String, Instant)>,
    /// Present while the stats widget is enabled.
    stats_sampler: Option<crate::sysstats::Sampler>,
    stats_interval: Option<u32>,
    tuck_enabled: bool,
    /// Stay at the configured edge while the app behind shows nothing there.
    stay_over_empty: bool,
    /// The previous reading of that space while an app is behind. A move
    /// either way during re-checks takes two agreeing readings in a row, so
    /// a passing tooltip or a flicker never bounces the island.
    empty_reading: Option<bool>,
    window_events: Option<occlusion::WindowEvents>,
    occlusion_pending: bool,
    warned_disconnected: bool,
}

impl IslandHost {
    pub fn new(
        hwnd: HWND,
        shared: Arc<RwLock<Config>>,
        demo: bool,
        demo_state: Option<usize>,
    ) -> WinResult<Box<Self>> {
        let config = read_config(&shared);
        let layout = compute_window_layout(&config, 0.0)?;
        apply_window_layout(hwnd, layout)?;
        let file_drop = crate::file_drop::Registration::new(hwnd)?;
        file_drop.set_enabled(config.widgets.file_converter);
        let (converter_tx,converter_rx)=crate::converter::channel();

        let hit = Arc::new(Mutex::new(HitRegion::default()));
        let (tx, rx) = unbounded();
        let renderer_config = RendererConfig {
            hwnd,
            pixel_width: layout.width as u32,
            pixel_height: layout.height as u32,
            dpi: layout.dpi as f32,
            logical_width: WINDOW_LOGICAL_WIDTH,
            logical_height: layout.logical_height,
            anchor_top: layout.anchor_top,
            glass: wants_glass(&config),
        };
        let render_hit = Arc::clone(&hit);
        let bars = Arc::new(BarLevels::default());
        let render_bars = Arc::clone(&bars);
        let notify = hwnd.0 as isize;
        let thread = std::thread::Builder::new()
            .name("islet-render".to_owned())
            .spawn(move || render_thread(renderer_config, render_hit, render_bars, rx, notify))?;
        let (media_tx, media_rx) = unbounded();
        let (dictation_tx, dictation_rx) = unbounded();
        let volume = match VolumeHandle::start() {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::warn!(%error, "could not start the volume thread");
                None
            }
        };

        let mut host = Box::new(Self {
            gesture: None,
            file_drop: Some(file_drop), converter_job: None, converter_tx, converter_rx,
            converter_generation: 0, converter_paths: Vec::new(), converter_outputs: Vec::new(),
            preview: None,
            preview_pending: None,
            glass: wants_glass(&config),
            tasks: crate::tasks::Tasks::new(crate::paths::Paths::discover().config_dir.join("tasks.toml")),
            lyrics_open: false,
            lyrics: None,
            lyrics_scroll: None,
            lyrics_song: None,
            appearance: [
                config.general.top_margin_percent,
                config.general.bottom_margin_percent,
                config.general.top_expanded_scale,
                config.general.bottom_expanded_scale,
            ],
            hwnd,
            shared,
            state: IslandState {
                calculator: config.widgets.calculator.then(widgets::Calculator::default),
                stats: config
                    .widgets
                    .system_stats
                    .then(widgets::SystemStats::default),
                idle_style: config.general.idle_style,
                expand_on: config.general.expand_on,
                glance: config.general.always_on.then_some(config.general.glance),
                corner: config.general.corner,
                ..IslandState::default()
            },
            hit,
            tx,
            thread: Some(thread),
            anchor_top: layout.anchor_top,
            hide_in_fullscreen: config.general.hide_in_fullscreen,
            follow_cursor: config.general.monitor == MonitorChoice::FollowCursor,
            idle_style: config.general.idle_style,
            fullscreen_hidden: false,
            tracking_mouse: false,
            dpi: layout.dpi,
            pixel_width: layout.width as u32,
            pixel_height: layout.height as u32,
            logical_height: layout.logical_height,
            last_layout: Some(layout),
            home_layout: Some(layout),
            demo: None,
            demo_dock: std::env::var_os("ISLET_DEMO_DOCK").is_some_and(|value| value != "0"),
            poll_interval: None,
            appbar: false,
            generation: 0,
            morph_box: None,
            last_target: None,
            last_target_anchor_top: None,
            last_sent_anchor_top: Some(layout.anchor_top),
            traveling: false,
            window_side: 0.0,
            relocating: false,
            region: None,
            bars,
            media: None,
            media_tx,
            media_rx,
            last_media: Vec::new(),
            media_focus: None,
            media_held: false,
            press_armed: false,
            dictation: None,
            dictation_tx,
            dictation_rx,
            ai_downloading: false,
            night_light: None,
            bluetooth: None,
            source_icons: None,
            spotify: None,
            gmail: None,
            mail: islet_core::config::MailConfig { gmail_codes: false, ..Default::default() },
            spotify_enabled: config.media.spotify,
            collapse_grace_until: None,
            spotify_key_saved: None,
            lens: None,
            onyx_drop: None,
            drop_batch: Vec::new(),
            drop_batch_at: None,
            loopback: None,
            volume,
            real_bars: config.media.real_bars,
            color_tint: config.media.color_tint,
            music_filter: music_filter(&config),
            scrubbing: false,
            volume_dragging: false,
            media_hover: None,
            widget_hover: None,
            calculator_return_focus: None,
            calculator_accepts_focus: false,
            widget_scroll: widgets::ScrollGate::default(),
            stats_sampler: needs_sampler(&config).then(crate::sysstats::Sampler::new),
            remembered: crate::last_music::load(&crate::paths::Paths::discover().data_dir),
            resume_pending: None,
            stats_interval: None,
            tuck_enabled: config.general.position.docks_over_apps(),
            stay_over_empty: config.general.stay_over_empty_space,
            empty_reading: None,
            window_events: None,
            occlusion_pending: false,
            warned_disconnected: false,
        });

        host.state.media_paused_ms = config.media.pause_hide_seconds.saturating_mul(1_000);
        // The startup greeting, once per launch (not in the demo).
        if !demo && demo_state.is_none() {
            host.state.intro = true;
            unsafe {
                SetTimer(Some(hwnd), TIMER_INTRO, INTRO_MS, None);
            }
        }
        host.register_appbar();
        host.send_snapshot();
        host.update_poll_timer();
        host.update_stats_timer();
        host.update_clock();
        if config.media.enabled && demo_state.is_none() && !demo {
            host.start_media();
        }
        if demo_state.is_none() && !demo {
            host.send_remembered();
        }
        if let Some(step) = demo_state {
            host.demo = Some(Demo { step });
            host.demo_advance();
        } else if demo {
            host.demo = Some(Demo { step: 0 });
            unsafe {
                SetTimer(Some(hwnd), TIMER_DEMO, DEMO_INTERVAL_MS, None);
            }
            host.demo_advance();
        }
        if !demo && demo_state.is_none() {
            host.start_dictation(&config);
            let hwnd = hwnd.0 as isize;
            host.night_light = Some(crate::night_light::NightLight::spawn(
                &config.night_light,
                Box::new(move |on, announce| {
                    let island = Some(HWND(hwnd as *mut _));
                    // SAFETY: non-blocking posts to the island window.
                    unsafe {
                        let _ = PostMessageW(island, WM_APP_NIGHT_STATE, WPARAM(usize::from(on)), LPARAM(0));
                        if announce {
                            let _ = PostMessageW(island, WM_APP_NIGHT_LIGHT, WPARAM(usize::from(on)), LPARAM(0));
                        }
                    }
                }),
            ));
            host.set_bluetooth(config.media.bluetooth);
            host.set_gmail(&config.mail);
            let mut lens = crate::lens::Lens::new(HWND(hwnd as *mut _));
            lens.configure(&config.lens);
            host.lens = Some(lens);
            host.set_onyx_drop(config.drop.enabled);
        }
        // After the demo is set up: the demo never tucks.
        host.update_window_events();
        Ok(host)
    }

    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
    }

    pub fn shutdown(&mut self) {
        self.file_drop = None;
        self.onyx_drop = None;
        self.converter_job = None;
        self.release_calculator_focus();
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_HOVER_EXPAND);
            let _ = KillTimer(Some(self.hwnd), TIMER_HOVER_COLLAPSE);
            let _ = KillTimer(Some(self.hwnd), TIMER_DONE_EXPIRY);
            let _ = KillTimer(Some(self.hwnd), TIMER_POLL);
            let _ = KillTimer(Some(self.hwnd), TIMER_DEMO);
            let _ = KillTimer(Some(self.hwnd), TIMER_MEDIA_PAUSED);
            let _ = KillTimer(Some(self.hwnd), TIMER_OCCLUSION);
            let _ = KillTimer(Some(self.hwnd), TIMER_EMPTY_CHECK);
            let _ = KillTimer(Some(self.hwnd), TIMER_MEDIA_CONDENSE);
            let _ = KillTimer(Some(self.hwnd), TIMER_STATS);
            let _ = KillTimer(Some(self.hwnd), TIMER_CLOCK);
        }
        self.stats_sampler = None;
        self.window_events = None;
        self.dictation = None;
        // Puts the screens' colours back.
        self.night_light = None;
        self.bluetooth = None;
        self.spotify = None;
        self.gmail = None;
        self.lens = None;
        self.loopback = None;
        self.media = None;
        self.poll_interval = None;
        self.unregister_appbar();
        if let Some(thread) = self.thread.take() {
            let _ = self.tx.send(RenderCommand::Stop);
            let _ = thread.join();
        }
        if let Ok(mut hit) = self.hit.lock() {
            *hit = HitRegion::default();
        }
    }

    pub fn apply_config(&mut self) {
        let config = read_config(&self.shared);
        if let Some(drop)=&self.file_drop {
            drop.set_enabled(config.widgets.file_converter && !self.state.converter.as_ref().is_some_and(|c|c.stage==islet_core::converter::ConversionStage::Running));
        }
        self.update_glass(&config);
        self.appearance = [
            config.general.top_margin_percent,
            config.general.bottom_margin_percent,
            config.general.top_expanded_scale,
            config.general.bottom_expanded_scale,
        ];
        if let Some(dictation) = &self.dictation {
            dictation.configure(&config.dictation);
        }
        if let Some(night_light) = &self.night_light {
            night_light.configure(&config.night_light);
            // Live (not the demo): earbuds, as the setting says.
            self.set_bluetooth(config.media.bluetooth);
            self.spotify_enabled = config.media.spotify;
            self.set_gmail(&config.mail);
        }
        if let Some(lens) = &mut self.lens {
            lens.configure(&config.lens);
            self.set_onyx_drop(config.drop.enabled);
        }
        self.anchor_top = config.general.position.home_is_top();
        self.hide_in_fullscreen = config.general.hide_in_fullscreen;
        self.follow_cursor = config.general.monitor == MonitorChoice::FollowCursor;
        self.idle_style = config.general.idle_style;
        self.dispatch(IslandEvent::SetCalculatorEnabled(config.widgets.calculator));
        if needs_sampler(&config) != self.stats_sampler.is_some() {
            self.stats_sampler = needs_sampler(&config).then(crate::sysstats::Sampler::new);
        }
        self.dispatch(IslandEvent::SetStatsEnabled(config.widgets.system_stats));
        self.tasks.configure(&config.widgets);
        self.refresh_tasks();
        self.state.corner = config.general.corner;
        self.dispatch(IslandEvent::SetGlance(
            config.general.always_on.then_some(config.general.glance),
        ));
        self.update_clock();
        self.dispatch(IslandEvent::SetIdleStyle(self.idle_style));
        self.dispatch(IslandEvent::SetExpandTrigger(config.general.expand_on));
        self.dispatch(IslandEvent::SetMediaPauseDelay(
            config.media.pause_hide_seconds.saturating_mul(1_000),
        ));
        if self.demo.is_none() {
            match (config.media.enabled, self.media.is_some()) {
                (true, false) => self.start_media(),
                (false, true) => {
                    self.media = None;
                    self.last_media.clear();
                    self.media_focus = None;
                    self.dispatch_all([
                        IslandEvent::SetOtherMedia(None),
                        IslandEvent::SetMedia(None),
                    ]);
                }
                _ => {}
            }
        }
        if let Some(service) = &self.media {
            service.set_pause_hold(media_pause_hold(&config));
        }
        let filter = music_filter(&config);
        if filter != self.music_filter {
            if let Some(service) = &self.media {
                service.set_filter(filter.clone());
            }
            self.music_filter = filter;
        }
        self.tuck_enabled = config.general.position.docks_over_apps();
        self.stay_over_empty = config.general.stay_over_empty_space;
        if !self.tuck_enabled {
            // Drop the hooks before the window starts moving so the last
            // occlusion check cannot re-tuck it mid-reposition.
            self.window_events = None;
        }
        if let Err(error) = self.reposition() {
            tracing::warn!(%error, "could not reposition island window");
        }
        self.update_window_events();
        let tint_changed = self.color_tint != config.media.color_tint;
        self.real_bars = config.media.real_bars;
        self.color_tint = config.media.color_tint;
        if tint_changed {
            self.apply_media();
        }
        if self.demo.is_none() {
            // Also shows it again when hiding in full screen was turned off.
            self.update_fullscreen();
        } else if self.fullscreen_hidden {
            self.set_fullscreen_hidden(false);
        }
        self.update_poll_timer();
        self.send_snapshot();
    }

    pub fn handle_message(
        &mut self,
        _hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        if message == crate::lens::tools_message() {
            self.on_lens_report(wparam, lparam);
            return Some(LRESULT(0));
        }
        if message == gmail_message() {
            // From Settings: 1 adds an account, 0 disconnects them all,
            // REMOVE_ACCOUNT + n removes the n-th; anything else is not
            // Settings.
            const REMOVE_ACCOUNT: usize = 0x100;
            let which = match wparam.0 {
                0 => Some(None),
                n if (REMOVE_ACCOUNT..REMOVE_ACCOUNT + crate::gmail::MOST_ACCOUNTS).contains(&n) => Some(Some(n - REMOVE_ACCOUNT)),
                _ => None,
            };
            if wparam.0 == 1 {
                self.mail.gmail_codes = true;
                self.gmail_worker().connect();
                self.notify("Connect Gmail", "Finish signing in in your browser");
            } else if let Some(which) = which {
                // Started if need be, so the key is forgotten either way.
                self.gmail_worker().disconnect(which);
                if which.is_none() {
                    self.clear_code();
                }
            }
            return Some(LRESULT(0));
        }
        if message == spotify_message() {
            // From Settings: 1 connects, 0 disconnects; anything else is
            // not Settings.
            if wparam.0 > 1 {
                return Some(LRESULT(0));
            }
            let dir = crate::paths::Paths::discover().config_dir;
            let hwnd = self.hwnd;
            let spotify = self.spotify.get_or_insert_with(|| crate::spotify::Spotify::start(hwnd, dir));
            if wparam.0 == 1 {
                spotify.connect();
            } else {
                spotify.disconnect();
            }
            return Some(LRESULT(0));
        }
        if message == crate::tasks::changed_message() {
            self.tasks.reload();
            self.refresh_tasks();
            return Some(LRESULT(0));
        }
        match message {
            windows::Win32::UI::WindowsAndMessaging::WM_CONTEXTMENU => {
                unsafe {
                    if let Ok(tray) = windows::Win32::UI::WindowsAndMessaging::FindWindowW(
                        w!("IsletTrayWindow"),
                        None,
                    ) {
                        let _ = PostMessageW(
                            Some(tray),
                            windows::Win32::UI::WindowsAndMessaging::WM_CONTEXTMENU,
                            wparam,
                            lparam,
                        );
                    }
                }
                Some(LRESULT(0))
            }
            PREVIEW_ATTACH => {
                let anchor = HWND(wparam.0 as *mut _);
                if preview_anchor_visible(anchor) {
                    if self.preview == Some(anchor) {
                        if self.preview_pending == Some(None) {
                            self.preview_pending = Some(Some(anchor));
                        }
                        self.refresh_preview();
                        self.send_snapshot();
                    } else if self.preview_pending != Some(Some(anchor)) {
                        unsafe {
                            let _ = SetPropW(
                                anchor,
                                w!("IsletPreviewAttached"),
                                Some(HANDLE(std::ptr::without_provenance_mut(1))),
                            );
                        }
                        self.preview_pending = Some(Some(anchor));
                        self.begin_departure();
                    }
                }
                Some(LRESULT(0))
            }
            PREVIEW_DETACH => {
                if self.preview_pending != Some(None)
                    && (self.preview.is_some_and(|h| h.0 as usize == wparam.0)
                        || self.preview_pending == Some(Some(HWND(wparam.0 as *mut _))))
                {
                    self.detach_preview();
                }
                Some(LRESULT(0))
            }
            PREVIEW_DEPARTED => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_PREVIEW_HANDOFF);
                }
                if let Some(next) = self.preview_pending.take() {
                    if let Some(old) = self.preview {
                        unsafe {
                            let _ = RemovePropW(old, w!("IsletPreviewAttached"));
                        }
                    }
                    self.preview = next.filter(|h| {
                        let visible = preview_anchor_visible(*h);
                        if !visible {
                            unsafe {
                                let _ = RemovePropW(*h, w!("IsletPreviewAttached"));
                            }
                        }
                        visible
                    });
                    if self.preview.is_none() {
                        self.set_fullscreen_hidden(false);
                    }
                    self.last_layout = None;
                    self.last_target = None;
                    self.last_sent_anchor_top = None;
                    self.last_target_anchor_top = None;
                    self.morph_box = None;
                    self.state.tucked = false;
                    let _ = self.reposition_layout();
                    self.send_snapshot();
                    let _ = self.tx.send(RenderCommand::Arrive);
                    self.set_click_through(false);
                    self.update_window_events();
                    self.update_poll_timer();
                    if let Some(anchor) = self.preview {
                        unsafe {
                            let _ = SetPropW(
                                anchor,
                                w!("IsletPreviewAttached"),
                                Some(HANDLE(std::ptr::without_provenance_mut(2))),
                            );
                        }
                    }
                } else if self.relocating {
                    self.finish_relocation();
                }
                Some(LRESULT(0))
            }
            WM_NCHITTEST => Some(self.hit_test(lparam)),
            WM_HOTKEY if wparam.0 == crate::lens::HOTKEY_ID as usize => {
                // Tell the lens, before it captures, whether the island can
                // be its toolbar. Not while it sits in Settings' live preview
                // (the tools would go there, under the frozen screen) or is
                // hidden: then the lens keeps its own toolbar.
                let toolbar = self.preview.is_none() && self.preview_pending.is_none() && !self.fullscreen_hidden;
                unsafe {
                    if toolbar {
                        let _ = SetPropW(self.hwnd, w!("OnyxLensToolbar"), Some(HANDLE(std::ptr::without_provenance_mut(1))));
                    } else {
                        let _ = RemovePropW(self.hwnd, w!("OnyxLensToolbar"));
                    }
                }
                if let Some(lens) = &mut self.lens {
                    lens.on_hotkey();
                    unsafe {
                        SetTimer(Some(self.hwnd), TIMER_LENS_CAPTURE, 1500, None);
                    }
                }
                Some(LRESULT(0))
            }
            crate::file_drop::MESSAGE => { self.on_file_drop(); Some(LRESULT(0)) }
            crate::converter::MESSAGE => { self.on_converter_update(); Some(LRESULT(0)) }
            WM_MOUSEMOVE if self.gesture.is_some() => {
                self.move_gesture();
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE if self.scrubbing => {
                if let Some((x, y, width)) = self.media_point(lparam) {
                    self.set_scrub(scrub_fraction(x, y, width, true));
                }
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE if self.volume_dragging => {
                if let Some((x, y, width)) = self.media_point(lparam) {
                    if let Some(fraction) = volume_fraction(x, y, width, true) {
                        self.set_volume(fraction);
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                self.track_mouse();
                self.dispatch_hover(self.cursor_inside());
                self.update_media_hover();
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL if self.state.lyrics_visible() => {
                let delta = ((wparam.0 >> 16) as u16 as i16) as f32;
                self.scroll_lyrics(-delta / 120.0 * 44.0);
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let mut point = point_from_lparam(lparam);
                if self.state.widget_navigation_available()
                    && self.shape_settled()
                    && !self.scrubbing
                    && !self.volume_dragging
                    && unsafe { ScreenToClient(self.hwnd, &mut point) }.as_bool()
                    && self.widget_point(point).is_some()
                {
                    let delta = ((wparam.0 >> 16) as u16 as i16) as i32;
                    if let Some(forward) = self.widget_scroll.push(delta, clock_now()) {
                        self.set_widget_hover(None);
                        self.set_media_hover(None);
                        self.dispatch(IslandEvent::CycleWidget { forward });
                        self.focus_calculator();
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking_mouse = false;
                if self.gesture.is_none() && !self.scrubbing && !self.volume_dragging {
                    self.set_media_hover(None);
                    self.set_widget_hover(None);
                    self.dispatch_hover(false);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                if self.begin_gesture() { return Some(LRESULT(0)); }
                // While the island is still growing or shrinking, what is under
                // the pointer on screen is not the layout the controls use.
                // Ignore the whole press rather than guess.
                self.press_armed = self.shape_settled();
                if !self.press_armed {
                    return Some(LRESULT(0));
                }
                if let Some((x, y, width)) = self.media_point(lparam) {
                    let seekable = self.media_duration().is_some();
                    if let Some(fraction) = scrub_fraction(x, y, width, false).filter(|_| seekable)
                    {
                        self.scrubbing = true;
                        self.set_media_hover(Some(MediaHover::Seek));
                        unsafe {
                            SetCapture(self.hwnd);
                        }
                        self.set_scrub(Some(fraction));
                    } else if let Some(fraction) = self
                        .state
                        .media
                        .as_ref()
                        .and_then(|media| media.volume)
                        .and_then(|_| volume_fraction(x, y, width, false))
                    {
                        self.volume_dragging = true;
                        self.set_media_hover(Some(MediaHover::Volume));
                        unsafe {
                            SetCapture(self.hwnd);
                        }
                        self.set_volume(fraction);
                    }
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                if self.gesture.is_some() {
                    self.finish_gesture(true);
                    return Some(LRESULT(0));
                }
                let armed = std::mem::take(&mut self.press_armed);
                if self.scrubbing {
                    self.finish_scrub(true);
                } else if self.volume_dragging {
                    self.finish_volume();
                } else if !armed || !self.shape_settled() {
                    // Pressed or released mid-animation: not a click.
                } else if self.handle_code_click(lparam) {
                    // The one-time code: copied, or closed.
                } else if self.handle_lens_click(lparam) {
                    // A tool on the lens toolbar, or the toolbar around it.
                } else if self.handle_notice_click(lparam) {
                    // The opened notice's button (Download).
                } else if self.handle_lyrics_click(lparam) {
                    // A button or a line on the lyrics view.
                } else if self.handle_converter_click(lparam) || self.handle_widget_click(lparam) {
                    // Widget controls never toggle or operate the music player.
                } else if self.media_bubble_hit(lparam) {
                    self.switch_player();

                } else if let Some(action) = self
                    .media_point(lparam)
                    .and_then(|(x, y, width)| expanded_action_at(x, y, width))
                {
                    self.media_action(action);
                } else {
                    self.click_island();
                }
                self.focus_calculator();
                if self.state.tasks_visible() {
                    self.push_tasks();
                }
                Some(LRESULT(0))
            }
            WM_CHAR if self.state.search_visible() && self.calculator_keyboard_active() => {
                match char::from_u32(wparam.0 as u32) {
                    Some('\r') => self.run_search(),
                    Some('\u{1b}') => self.close_search(),
                    // Ctrl+V.
                    Some('\u{16}') => {
                        if let Some(text) = clipboard_text() {
                            self.edit_search(|card| text.chars().filter(|c| !c.is_control()).fold(false, |changed, c| card.type_char(c) | changed));
                        }
                    }
                    Some(c) => {
                        let repeats = (lparam.0 as u16).clamp(1, 64);
                        self.edit_search(|card| (0..repeats).fold(false, |changed, _| card.type_char(c) | changed));
                    }
                    None => {}
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN if self.state.search_visible() && self.calculator_keyboard_active() => None,
            WM_CHAR if self.state.tasks_visible() && self.calculator_keyboard_active() => {
                let typed = match char::from_u32(wparam.0 as u32) {
                    // Ctrl+V.
                    Some('\u{16}') => clipboard_text().is_some_and(|text| self.tasks.paste(&text)),
                    Some(c) => {
                        let repeats = (lparam.0 as u16).clamp(1, 64);
                        (0..repeats).fold(false, |changed, _| self.tasks.type_char(c) | changed)
                    }
                    None => false,
                };
                if typed {
                    self.refresh_tasks();
                }
                Some(LRESULT(0))
            }
            // Keys become characters (Esc, Enter, Backspace) above.
            WM_KEYDOWN if self.state.tasks_visible() && self.calculator_keyboard_active() => None,
            WM_CHAR if self.converter_visible() && self.calculator_keyboard_active() => Some(LRESULT(0)),
            WM_KEYDOWN if self.converter_visible() && self.calculator_keyboard_active() => {
                self.handle_converter_key(wparam.0 as u16).then_some(LRESULT(0))
            }
            WM_CHAR if self.calculator_keyboard_active() => {
                if !calculator_shortcut_held() {
                    if let Some(key) = char::from_u32(wparam.0 as u32)
                        .and_then(widgets::CalculatorKey::from_character)
                    {
                        // Coalesced Windows repeats become one render snapshot.
                        let repeats = (lparam.0 as u16).clamp(1, 64) as usize;
                        self.dispatch_all((0..repeats).map(|_| IslandEvent::CalculatorKey(key)));
                    }
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN if self.calculator_keyboard_active() && !calculator_shortcut_held() => {
                let key = match wparam.0 as u16 {
                    value if value == VK_DELETE.0 || value == VK_ESCAPE.0 => {
                        Some(widgets::CalculatorKey::Clear)
                    }
                    value if value == VK_F9.0 => Some(widgets::CalculatorKey::Negate),
                    _ => None,
                };
                if let Some(key) = key {
                    self.dispatch(IslandEvent::CalculatorKey(key));
                    Some(LRESULT(0))
                } else {
                    None
                }
            }
            WM_KILLFOCUS => {
                // Another app was deliberately selected: never reclaim focus.
                self.calculator_return_focus = None;
                // The tasks page stops showing its typing caret.
                self.push_tasks();
                None
            }
            windows::Win32::UI::WindowsAndMessaging::WM_SETFOCUS => {
                self.push_tasks();
                None
            }
            WM_CAPTURECHANGED => {
                if self.gesture.is_some() { self.finish_gesture(false); }
                if self.scrubbing {
                    self.finish_scrub(false);
                } else if self.volume_dragging {
                    self.finish_volume();
                }
                Some(LRESULT(0))
            }
            WM_APP_WINDOWS_CHANGED => {
                if self.preview.is_some() {
                    self.refresh_preview();
                    return Some(LRESULT(0));
                }
                if !self.occlusion_pending {
                    self.occlusion_pending = true;
                    unsafe {
                        SetTimer(
                            Some(self.hwnd),
                            TIMER_OCCLUSION,
                            OCCLUSION_DEBOUNCE_MS,
                            None,
                        );
                    }
                }
                Some(LRESULT(0))
            }
            crate::source_icon::WM_APP_SOURCE_ICON => {
                let ready = self.source_icons.as_ref().map(crate::source_icon::SourceIcons::take).unwrap_or_default();
                self.dispatch_all(ready.into_iter().map(|(source, icon)| IslandEvent::SetSourceIcon(source, icon)));
                Some(LRESULT(0))
            }
            crate::spotify::WM_APP_SPOTIFY => {
                self.on_spotify();
                Some(LRESULT(0))
            }
            crate::gmail::WM_APP_GMAIL => {
                self.on_gmail();
                Some(LRESULT(0))
            }
            crate::onyx_drop::WM_APP_DROP => {
                self.on_onyx_drop();
                Some(LRESULT(0))
            }
            windows::Win32::UI::WindowsAndMessaging::WM_COPYDATA => {
                // SAFETY: lparam is this WM_COPYDATA's data, read before
                // returning.
                let paths = unsafe { crate::onyx_drop::paths_from_copydata(lparam) }?;
                self.offer_to_phone(&paths);
                Some(LRESULT(1))
            }
            crate::bluetooth::WM_APP_BLUETOOTH => {
                self.on_bluetooth();
                Some(LRESULT(0))
            }
            crate::lyrics::WM_APP_LYRICS => {
                if self.sync_lyrics() | self.sync_lyrics_found() {
                    self.send_snapshot();
                }
                Some(LRESULT(0))
            }
            WM_APP_NIGHT_STATE => {
                self.dispatch(IslandEvent::SetNightLight(wparam.0 != 0));
                Some(LRESULT(0))
            }
            WM_APP_NIGHT_LIGHT => {
                // The eyes for a moment, then a word on what happened.
                if self.demo.is_none() {
                    use islet_core::island::NightGreeting;
                    let greeting = if wparam.0 == 0 { NightGreeting::Morning } else { NightGreeting::Evening };
                    self.dispatch(IslandEvent::SetNightGreeting(Some(greeting)));
                    unsafe {
                        SetTimer(Some(self.hwnd), TIMER_NIGHT_GREETING, NIGHT_GREETING_MS, None);
                    }
                }
                Some(LRESULT(0))
            }
            WM_APP_DICTATION => {
                while let Ok(update) = self.dictation_rx.try_recv() {
                    match update {
                        UiUpdate::PauseMedia => islet_media::pause_playing_media(),
                        UiUpdate::ResumeMedia => islet_media::resume_paused_media(),
                        UiUpdate::Card(card) => {
                            let starting = card.is_some() && self.state.dictation.is_none();
                            self.dispatch(IslandEvent::SetDictation(card));
                            if starting {
                                self.log_dictation_visibility();
                            }
                        }
                        UiUpdate::Notice(notice) => {
                            // No offer to download what is downloading.
                            let offer = notice.action == Some(islet_core::island::NoticeAction::DownloadAiCleanup);
                            if !(offer && self.ai_downloading) {
                                self.dispatch(IslandEvent::SetDone(Some(notice)));
                            }
                        }
                        UiUpdate::Media(verb) => self.voice_media(verb),
                        UiUpdate::AiDownload(update) => self.ai_download_update(update),
                        UiUpdate::AddTask(text) => self.add_spoken_task(&text),
                    }
                }
                Some(LRESULT(0))
            }
            WM_APP_MEDIA => {
                let mut latest = None;
                while let Ok(info) = self.media_rx.try_recv() {
                    latest = Some(info);
                }
                if let Some(info) = latest {
                    self.last_media = info;
                    self.finish_resume();
                    // The opened player went away: the pill goes back to the
                    // first-started one, and a later return starts fresh.
                    if self.media_focus.as_ref().is_some_and(|focus| {
                        !self.last_media.iter().any(|info| &info.app_id == focus)
                    }) {
                        self.media_focus = None;
                    }
                    self.apply_media();
                }
                Some(LRESULT(0))
            }
            WM_MOUSEACTIVATE => {
                if self.calculator_keyboard_available() {
                    let previous = unsafe { GetForegroundWindow() };
                    if previous != self.hwnd && unsafe { IsWindow(Some(previous)) }.as_bool() {
                        self.calculator_return_focus = Some(previous);
                    }
                    Some(LRESULT(MA_ACTIVATE as isize))
                } else {
                    Some(LRESULT(MA_NOACTIVATE as isize))
                }
            }
            WM_TIMER => {
                if wparam.0 == TIMER_PREVIEW_HANDOFF {
                    return self.handle_message(self.hwnd, PREVIEW_DEPARTED, WPARAM(0), LPARAM(0));
                }
                self.on_timer(wparam.0);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_WINDOWPOSCHANGING => {
                if self.preview.is_some() {
                    return None;
                }
                let position = lparam.0 as *mut WINDOWPOS;
                if !position.is_null() {
                    let position = unsafe { &mut *position };
                    if position.flags.0 & SWP_NOZORDER.0 == 0
                        && position.hwndInsertAfter != HWND_TOPMOST
                    {
                        position.hwndInsertAfter = HWND_TOPMOST;
                    }
                }
                Some(LRESULT(0))
            }
            WM_APP_SETTLED => {
                if wparam.0 == self.generation && self.gesture.is_none() {
                    self.morph_box = None;
                    if self.traveling {
                        self.traveling = false;
                        self.set_click_through(false);
                    }
                    self.update_calculator_activation();
                    self.update_region();
                }
                Some(LRESULT(0))
            }
            WM_APP_APPBAR => {
                if wparam.0 as u32 == ABN_FULLSCREENAPP {
                    self.on_fullscreen_notification(lparam.0 != 0);
                }
                Some(LRESULT(0))
            }
            WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
                if message == WM_SETTINGCHANGE {
                    // Transparency effects (the frost) may have been turned
                    // on or off.
                    let config = read_config(&self.shared);
                    self.update_glass(&config);
                }
                if let Err(error) = self.reposition() {
                    tracing::warn!(%error, "could not reposition island window");
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn dispatch(&mut self, event: IslandEvent) {
        self.dispatch_all([event]);
    }

    /// Shows the list as it is now and sets the timer for what comes next.
    fn refresh_tasks(&mut self) {
        self.push_tasks();
        unsafe {
            match self.tasks.next_wake() {
                Some(wait) => {
                    SetTimer(Some(self.hwnd), TIMER_TASKS, wait.as_millis().clamp(10, 60_000) as u32, None);
                }
                None => {
                    let _ = KillTimer(Some(self.hwnd), TIMER_TASKS);
                }
            }
        }
    }

    /// "Remind me to…" said to the assistant.
    fn add_spoken_task(&mut self, text: &str) {
        let (title, body) = if !self.tasks.enabled {
            ("To-do list is off".to_owned(), "Turn it on in Onyx Settings, To-do.".to_owned())
        } else {
            // What was being typed in the to-do input stays there.
            let typed = std::mem::replace(&mut self.tasks.draft, text.to_owned());
            let added = self.tasks.add_draft_described();
            self.tasks.draft = typed;
            match added {
                Some((task, when)) => (
                    task,
                    when.map_or_else(|| "Added to your to-do list".to_owned(), |when| format!("Reminder {when}")),
                ),
                None => ("Nothing to add".to_owned(), "Say the task after \u{201c}remind me to\u{201d}.".to_owned()),
            }
        };
        self.dispatch(IslandEvent::SetDone(Some(NotificationCard {
            source: String::new(),
            title,
            body,
            level: AlertLevel::Success,
            icon: None,
            action: None,
            progress: None,
            device: None,
        })));
        self.refresh_tasks();
    }

    fn push_tasks(&mut self) {
        let typing = self.state.tasks_visible() && self.calculator_keyboard_active();
        let card = self.tasks.enabled.then(|| self.tasks.card(typing));
        self.dispatch(IslandEvent::SetTasks(card));
    }

    fn on_tasks_timer(&mut self) {
        for happening in self.tasks.tick() {
            let (title, body, action) = match happening {
                crate::tasks::Happening::Reminder(id, text) => {
                    (text, "Reminder".to_owned(), islet_core::island::NoticeAction::TaskDone(id))
                }
                crate::tasks::Happening::FocusEnded => (
                    "Focus session done".to_owned(),
                    format!("Take a {}-minute break.", self.tasks.break_minutes()),
                    islet_core::island::NoticeAction::StartBreak,
                ),
                crate::tasks::Happening::BreakEnded => (
                    "Break's over".to_owned(),
                    format!("Ready for {} more minutes?", self.tasks.focus_minutes()),
                    islet_core::island::NoticeAction::StartFocus,
                ),
            };
            if self.tasks.sound {
                unsafe {
                    let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(
                        windows::Win32::UI::WindowsAndMessaging::MB_ICONASTERISK,
                    );
                }
            }
            self.dispatch(IslandEvent::SetDone(Some(NotificationCard {
                source: String::new(),
                title,
                body,
                level: AlertLevel::Info,
                icon: None,
                action: Some(action),
                progress: None,
                device: None,
            })));
        }
        self.refresh_tasks();
    }

    fn update_glass(&mut self, config: &Config) {
        let glass = wants_glass(config);
        if glass != self.glass {
            self.glass = glass;
            let _ = self.tx.send(RenderCommand::Glass(glass));
        }
    }

    /// Applies several events as one change, so the renderer gets a single
    /// snapshot (two players swapping places is one move, not two).
    fn dispatch_all(&mut self, events: impl IntoIterator<Item = IslandEvent>) {
        let mut changed = false;
        for event in events {
            changed |= self.reduce_one(event);
        }
        changed |= self.sync_lyrics();
        changed |= self.sync_lyrics_found();
        changed |= self.sync_spotify_pill();
        self.want_source_icons();
        if changed {
            self.send_snapshot();
        }
        self.update_poll_timer();
        self.update_loopback();
        self.update_media_held();
        self.update_stats_timer();
    }

    /// Readings run only while the stats widget is enabled: every second
    /// while it is on screen, otherwise every two seconds and CPU only.
    fn update_stats_timer(&mut self) {
        let interval = self.stats_sampler.is_some().then(|| {
            if self.state.stats_visible() {
                STATS_VISIBLE_MS
            } else {
                STATS_BACKGROUND_MS
            }
        });
        if interval == self.stats_interval {
            return;
        }
        let became_visible = interval == Some(STATS_VISIBLE_MS);
        self.stats_interval = interval;
        unsafe {
            match interval {
                Some(ms) => {
                    SetTimer(Some(self.hwnd), TIMER_STATS, ms, None);
                }
                None => {
                    let _ = KillTimer(Some(self.hwnd), TIMER_STATS);
                }
            }
        }
        if became_visible {
            // Fill the card now rather than a second after it opens.
            self.sample_stats();
        }
    }

    fn sample_stats(&mut self) {
        let visible = self.state.stats_visible();
        let Some(sampler) = &mut self.stats_sampler else {
            return;
        };
        if visible {
            let reading = sampler.full();
            let hot = sampler.hot();
            self.dispatch_all([IslandEvent::SetStats(reading), IslandEvent::SetCpuHot(hot)]);
        } else if self.state.glance == Some(IdleGlance::Stats) || self.state.compact_widget == Some(IdleGlance::Stats) {
            let (cpu, memory) = sampler.light();
            let hot = sampler.hot();
            self.dispatch_all([
                IslandEvent::SetGlanceStats { cpu, memory },
                IslandEvent::SetCpuHot(hot),
            ]);
        } else {
            sampler.cpu();
            let hot = sampler.hot();
            self.dispatch(IslandEvent::SetCpuHot(hot));
        }
    }

    /// Keeps the always-on clock current: one wakeup a minute, on the
    /// minute, and none when the clock is not in use.
    fn update_clock(&mut self) {
        let wanted = matches!(
            self.state.compact_widget.or(self.state.glance),
            Some(IdleGlance::Clock)
        );
        unsafe {
            if wanted {
                SetTimer(Some(self.hwnd), TIMER_CLOCK, crate::clock::until_next_minute(), None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TIMER_CLOCK);
                return;
            }
        }
        let (time, long_date) = crate::clock::now();
        self.dispatch(IslandEvent::SetGlanceTime { time, long_date });
    }

    /// Runs one event through the reducer; true if the island changed.
    fn reduce_one(&mut self, event: IslandEvent) -> bool {
        let mut changed = false;
        for effect in reduce(&mut self.state, event, clock_now()) {
            match effect {
                Effect::ArmTimer { kind, after_ms } => self.arm_timer(kind, after_ms),
                Effect::CancelTimer(kind) => self.cancel_timer(kind),
                Effect::LayoutChanged | Effect::ContentChanged => changed = true,
            }
        }
        changed
    }

    /// Paused players keep their place while the pointer is on the island.
    fn update_media_held(&mut self) {
        let held = self.state.pointer_inside;
        if held != self.media_held {
            self.media_held = held;
            if let Some(service) = &self.media {
                service.set_held(held);
            }
        }
    }

    /// Hooks window events only while slim mode is enabled.
    fn update_window_events(&mut self) {
        // Also while hiding for full-screen apps: Windows does not tell
        // about every one (Firefox), so focus and size changes are watched.
        let wanted = self.preview.is_some()
            || ((self.tuck_enabled || self.hide_in_fullscreen) && self.demo.is_none());
        match (wanted, self.window_events.is_some()) {
            (true, false) => {
                self.window_events = Some(occlusion::WindowEvents::install(
                    self.hwnd,
                    WM_APP_WINDOWS_CHANGED,
                ));
            }
            (false, true) => self.window_events = None,
            _ => {}
        }
        self.update_tucked();
    }

    /// Slims the island while an app window overlaps where it normally sits.
    /// The window already spans the work area, so the renderer simply springs
    /// the same pill to the other edge.
    fn update_tucked(&mut self) {
        if self.gesture.is_some() { return; }
        if self.preview.is_some() || self.preview_pending.is_some() {
            return;
        }
        // The demo drives docking itself; real occlusion is not monitored.
        if self.demo.is_some() {
            return;
        }
        let behind = self.tuck_enabled && self.window_events.is_some() && self.window_behind_island();
        let tucked = behind && !self.home_space_is_empty();
        // Content under the island can change without any window event (a
        // new tab, a title), so look again now and then, but only while an
        // app is actually behind it.
        let recheck = behind && self.stay_over_empty;
        unsafe {
            if recheck {
                SetTimer(Some(self.hwnd), TIMER_EMPTY_CHECK, EMPTY_CHECK_MS, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TIMER_EMPTY_CHECK);
            }
        }
        if !behind {
            self.empty_reading = None;
        }
        if tucked == self.state.tucked {
            return;
        }
        self.dispatch(IslandEvent::SetTucked(tucked));
    }

    /// The app behind the island shows one flat colour where the island sits
    /// (and a margin around it), so the island can stay there.
    fn home_space_is_empty(&mut self) -> bool {
        if !self.stay_over_empty {
            return false;
        }
        // In use, or still moving (its own shape would be in the sample):
        // keep the verdict.
        if self.state.expanded
            || self.state.pointer_inside
            || self.traveling
            || self.morph_box.is_some()
        {
            return !self.state.tucked;
        }
        let Some(home) = self.home_layout else {
            return false;
        };
        let scale = home.dpi as f32 / 96.0;
        let to_screen = |rect: Rect| {
            Rect::new(
                home.x as f32 + rect.x * scale,
                home.y as f32 + rect.y * scale,
                rect.width * scale,
                rect.height * scale,
            )
        };
        // The small pill where it rests, its own edge (or glow), and a 2px
        // ring beyond that: only the ring is judged while the island sits
        // there; from the other edge, the whole spot is.
        let footprint = self.home_footprint(home);
        let own = if self.state.cpu_hot {
            OWN_GLOW_DP
        } else {
            OWN_EDGE_DP
        };
        let zone = to_screen(footprint.inflate(own + EMPTY_MARGIN_DP));
        let exclude = (!self.state.tucked).then(|| to_screen(footprint.inflate(own)));
        let empty = occlusion::zone_is_blank(zone, exclude).unwrap_or(false);
        let previous = self.empty_reading.replace(empty);
        match previous {
            // A changed reading must repeat before the island moves.
            Some(previous) if previous != empty => !self.state.tucked,
            _ => empty,
        }
    }

    /// Where the resting pill sits at the configured edge (logical pixels),
    /// at the size it has now (shrunk while music has played a while).
    fn home_footprint(&self, home: WindowLayout) -> Rect {
        let margin = if home.anchor_top {
            self.appearance[0]
        } else {
            self.appearance[1]
        };
        let size = if self.state.cornered() { islet_core::island::CORNER_EYES } else { self.state.resting_size() };
        islet_core::island::arrange_on(
            size,
            None,
            0.0,
            islet_core::island::EDGE_GAP_DP + home.logical_height * margin / 100.0,
            WINDOW_LOGICAL_WIDTH,
            home.logical_height,
            if home.anchor_top { 0.0 } else { 1.0 },
            self.window_side,
        )
        .main
    }

    fn window_behind_island(&self) -> bool {
        let Some(home) = self.home_layout else {
            return false;
        };
        // The island's own footprint at the configured edge, in screen
        // pixels: exactly where the resting pill is drawn, nothing more. A
        // window may be anywhere else on the screen without disturbing it.
        let scale = home.dpi as f32 / 96.0;
        let compact = self.home_footprint(home);
        let zone = Rect::new(
            home.x as f32 + compact.x * scale,
            home.y as f32 + compact.y * scale,
            compact.width * scale,
            compact.height * scale,
        );
        occlusion::window_behind(zone)
    }

    fn start_dictation(&mut self, config: &Config) {
        let hwnd = self.hwnd.0 as isize;
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            // SAFETY: a non-blocking post to the island window.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut _)),
                    WM_APP_DICTATION,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
        let models = crate::paths::Paths::discover().model_dir;
        match dictation::spawn(&config.dictation, models, self.dictation_tx.clone(), notify) {
            Ok(handle) => self.dictation = Some(handle),
            Err(error) => tracing::error!(%error, "could not start dictation"),
        }
    }

    /// Tray "Pause dictation": hotkeys pass through while paused.
    pub fn set_dictation_paused(&mut self, paused: bool) {
        if let Some(dictation) = &self.dictation {
            dictation.set_paused(paused);
        }
    }

    fn start_media(&mut self) {
        let tx = self.media_tx.clone();
        let hwnd = self.hwnd.0 as isize;
        let service = MediaService::start(self.music_filter.clone(), move |info| {
            if tx.send(info).is_ok() {
                // SAFETY: non-blocking post to the island window.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(hwnd as *mut _)),
                        WM_APP_MEDIA,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        });
        match service {
            Ok(service) => {
                service.set_pause_hold(media_pause_hold(&read_config(&self.shared)));
                self.media_held = false;
                self.media = Some(service);
            }
            Err(error) => tracing::warn!(%error, "could not start the media thread"),
        }
    }

    /// Converts the latest media report into the island's cards.
    fn apply_media(&mut self) {
        self.remember_playing();
        let events = self.media_events();
        self.dispatch_all(events);
    }

    /// Keeps the song now playing on disk, once per track and cover.
    fn remember_playing(&mut self) {
        let Some(info) = self
            .focused_media()
            .filter(|info| {
                info.playing
                    && !islet_core::music::is_chat_app(&format!("{} {}", info.app_id, info.source))
            })
        else {
            return;
        };
        let card = MediaCard {
            title: info.title.clone(),
            artist: info.artist.clone(),
            source: info.source.clone(),
            playing: true,
            timeline: None,
            art: info.art.clone(),
            accent: info.accent,
            scrub: None,
            volume: None,
            device: None,
            source_icon: None,
            lyrics: false,
            spotify: Default::default(),
            skips: Default::default(),
        };
        let next = crate::last_music::Remembered::from_live(&info.app_id, &card);
        if self.remembered.as_ref().is_some_and(|known| known.same_as(&next)) {
            return;
        }
        crate::last_music::save(&crate::paths::Paths::discover().data_dir, &next);
        self.remembered = Some(next);
        self.send_remembered();
    }

    /// Hands the remembered song to the island for its opened view.
    fn send_remembered(&mut self) {
        let card = self.remembered.as_ref().map(|remembered| MediaCard {
            accent: remembered.card.accent.filter(|_| self.color_tint),
            ..remembered.card.clone()
        });
        self.dispatch(IslandEvent::SetRemembered(card));
    }

    /// Presses play on a player relaunched for the remembered song: on its
    /// media session once that appears, or, if the app reports none (Spotify
    /// until something plays), on its own window. Only that app is touched.
    fn finish_resume(&mut self) {
        let Some((app_id, asked)) = self.resume_pending.clone() else {
            return;
        };
        let done = if asked.elapsed() > RESUME_WAIT {
            true
        } else if let Some(info) = self.last_media.iter().find(|info| info.app_id == app_id) {
            if !info.playing {
                if let Some(service) = &self.media {
                    service.send(&app_id, MediaCommand::TogglePlayPause);
                }
            }
            true
        } else if asked.elapsed() >= RESUME_NUDGE_AFTER {
            let source = self
                .remembered
                .as_ref()
                .map(|remembered| remembered.card.source.clone())
                .unwrap_or_default();
            match find_app_window(&app_id, &source) {
                Some(window) => {
                    const APPCOMMAND_MEDIA_PLAY_PAUSE: isize = 14;
                    unsafe {
                        let _ = PostMessageW(
                            Some(window),
                            WM_APPCOMMAND,
                            WPARAM(self.hwnd.0 as usize),
                            LPARAM(APPCOMMAND_MEDIA_PLAY_PAUSE << 16),
                        );
                    }
                    true
                }
                None => false,
            }
        } else {
            false
        };
        if done {
            self.resume_pending = None;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_RESUME);
            }
        }
    }

    /// The player in the main pill: the one the user switched to, else the
    /// first-started one.
    fn focused_media(&self) -> Option<&MediaInfo> {
        self.media_focus
            .as_ref()
            .and_then(|focus| self.last_media.iter().find(|info| &info.app_id == focus))
            .or_else(|| self.last_media.first())
    }

    /// Main-pill and bubble cards for the current players.
    fn media_events(&self) -> Vec<IslandEvent> {
        if self.demo.is_some() {
            return Vec::new();
        }
        let main = self.focused_media();
        let other = self
            .last_media
            .iter()
            .find(|info| Some(info.app_id.as_str()) != main.map(|main| main.app_id.as_str()));
        let scrub = self
            .state
            .media
            .as_ref()
            .and_then(|media| media.scrub)
            .filter(|_| self.scrubbing);
        let volume = self.volume.as_ref().and_then(VolumeHandle::read);
        let card = |info: &MediaInfo| MediaCard {
            title: info.title.clone(),
            artist: info.artist.clone(),
            source: info.source.clone(),
            playing: info.playing,
            timeline: (info.duration > 0.0).then(|| Timeline {
                position: info.position,
                duration: info.duration,
                sampled_at: clock_now(),
                rate: info.rate,
            }),
            art: info.art.clone(),
            accent: info.accent.filter(|_| self.color_tint),
            scrub: None,
            volume: None,
            device: None,
            source_icon: None,
            lyrics: false,
            spotify: Default::default(),
            skips: info.skips,
        };
        vec![
            IslandEvent::SetOtherMedia(other.map(card)),
            IslandEvent::SetMedia(main.map(|info| MediaCard {
                scrub,
                volume,
                ..card(info)
            })),
        ]
    }

    /// The island has finished moving: the render thread confirmed the last
    /// shape change settled, so what is on screen matches the hit zones.
    fn shape_settled(&self) -> bool {
        self.morph_box.is_none() && !self.traveling
    }

    /// True if a click at `lparam` landed on a second player's bubble.
    fn media_bubble_hit(&self, lparam: LPARAM) -> bool {
        let point = point_from_lparam(lparam);
        self.media_bubble_at(point.x, point.y)
    }

    /// True if the client pixel is on a second player's bubble.
    fn media_bubble_at(&self, x: i32, y: i32) -> bool {
        if !matches!(
            self.state.content().secondary,
            Some(islet_core::ContentCard::Media(_))
        ) {
            return false;
        }
        let Some(bubble) = self
            .target_frame(
                self.customized_layout(self.state.layout(), self.effective_anchor_top()),
                self.effective_anchor_top(),
            )
            .bubble
        else {
            return false;
        };
        let scale = self.dpi as f32 / 96.0;
        bubble.contains(x as f32 / scale, y as f32 / scale)
    }

    fn cursor_on_media_bubble(&self) -> bool {
        let mut point = POINT::default();
        unsafe { GetCursorPos(&mut point) }.is_ok()
            && unsafe { ScreenToClient(self.hwnd, &mut point) }.as_bool()
            && self.media_bubble_at(point.x, point.y)
    }

    /// Hover in or out of the island. The second player's bubble is a
    /// button: resting on it keeps the island as it is instead of expanding.
    fn dispatch_hover(&mut self, inside: bool) {
        if self.gesture.is_some() { return; }
        // The lens toolbar is a row of buttons: resting on it opens nothing.
        let inside = inside && self.state.lens.is_none();
        if inside {
            let on_switcher = self.cursor_on_media_bubble();
            self.dispatch_all([
                IslandEvent::HoverSwitcher(on_switcher),
                IslandEvent::HoverEnter,
            ]);
        } else {
            self.release_calculator_focus();
            self.dispatch_all([IslandEvent::HoverLeave, IslandEvent::HoverSwitcher(false)]);
        }
    }

    /// Opens the bubble's player in the expanded island; while expanded,
    /// the bubble then holds the other one, so clicking it swaps back.
    fn switch_player(&mut self) {
        if self.demo.is_some() {
            std::mem::swap(&mut self.state.media, &mut self.state.other_media);
            self.state.expanded = true;
            self.send_snapshot();
            return;
        }
        let shown = self.focused_media().map(|info| info.app_id.clone());
        let Some(next) = self
            .last_media
            .iter()
            .find(|info| Some(&info.app_id) != shown.as_ref())
            .map(|info| info.app_id.clone())
        else {
            return;
        };
        self.media_focus = Some(next);
        let mut events = self.media_events();
        events.push(IslandEvent::SetExpanded(true));
        self.dispatch_all(events);
    }

    /// Runs the loopback visualizer only while playing media is on screen.
    fn update_loopback(&mut self) {
        let wanted = self.real_bars
            && self.media.is_some()
            && !self.fullscreen_hidden
            && self.state.dictation.is_none()
            && !matches!(
                self.state.primary_card(),
                Some(islet_core::ContentCard::Calculator(_) | islet_core::ContentCard::Converter(_))
            )
            && self.state.media.as_ref().is_some_and(|media| media.playing);
        match (wanted, self.loopback.is_some()) {
            (true, false) => match Loopback::start(Arc::clone(&self.bars), clock_now_ms) {
                Ok(loopback) => self.loopback = Some(loopback),
                Err(error) => {
                    tracing::warn!(%error, "could not start the visualizer");
                    self.real_bars = false;
                }
            },
            (false, true) => self.loopback = None,
            _ => {}
        }
    }

    /// Local logical coordinates and pill width, if `lparam` (client pixels)
    /// is inside the expanded media pill.
    fn media_point(&self, lparam: LPARAM) -> Option<(f32, f32, f32)> {
        let layout = self.state.layout();
        let showing_media = self.state.expanded
            && layout.main == islet_core::island::MEDIA
            && matches!(
                self.state.primary_card(),
                Some(islet_core::ContentCard::Media(_))
            );
        if !showing_media {
            return None;
        }
        let scale = self.dpi as f32 / 96.0;
        // Client-area mouse messages carry client coordinates.
        let point = point_from_lparam(lparam);
        let layout = self.customized_layout(layout, self.effective_anchor_top());
        let main = self.target_frame(layout, self.effective_anchor_top()).main;
        Some((
            (point.x as f32 / scale - main.x) / layout.content_scale,
            (point.y as f32 / scale - main.y) / layout.content_scale,
            main.width / layout.content_scale,
        ))
    }

    fn widget_point(&self, point: POINT) -> Option<(f32, f32)> {
        if !self.state.expanded || self.traveling || self.fullscreen_hidden {
            return None;
        }
        let layout = self.customized_layout(self.state.layout(), self.effective_anchor_top());
        let main = self.target_frame(layout, self.effective_anchor_top()).main;
        let dpi = self.dpi as f32 / 96.0;
        let (x, y) = (point.x as f32 / dpi, point.y as f32 / dpi);
        main.contains(x, y).then_some((
            (x - main.x) / layout.content_scale,
            (y - main.y) / layout.content_scale,
        ))
    }

    /// A point on the one-time code card (shown open or not), in its own
    /// logical pixels.
    fn code_point(&self, point: POINT) -> Option<(f32, f32)> {
        if self.state.mail.is_none() || self.traveling || self.fullscreen_hidden {
            return None;
        }
        let top = self.effective_anchor_top();
        let layout = self.customized_layout(self.state.layout(), top);
        let main = self.target_frame(layout, top).main;
        let dpi = self.dpi as f32 / 96.0;
        let (x, y) = (point.x as f32 / dpi, point.y as f32 / dpi);
        main.contains(x, y).then_some((
            (x - main.x) / layout.content_scale,
            (y - main.y) / layout.content_scale,
        ))
    }

    /// A click on the code card copies the code, or closes the card.
    fn handle_code_click(&mut self, lparam: LPARAM) -> bool {
        use islet_core::otp::{MailBody, MailCard, MailItem};
        let Some(card) = self.state.mail.clone() else {
            return false;
        };
        let Some((x, y)) = self.code_point(point_from_lparam(lparam)) else {
            return false;
        };
        match (card.item_at(x, y), &card.body) {
            (Some(MailItem::Copy), MailBody::Code { code, .. }) => {
                if crate::gmail::copy_code(self.hwnd, code) {
                    let body = MailBody::Code { code: code.clone(), copied: true };
                    self.dispatch(IslandEvent::SetMail(Some(MailCard { body, ..card })));
                    // SAFETY: the island's own window and timer.
                    unsafe {
                        SetTimer(Some(self.hwnd), TIMER_CODE, islet_core::otp::COPIED_MS, None);
                    }
                }
            }
            (Some(MailItem::Open), MailBody::Message { link, .. }) => {
                // Only ever Gmail's own pages (the link is built by Onyx).
                if link.starts_with(crate::gmail::GMAIL_WEB) {
                    crate::spotify::shell_open(link, SW_SHOWNORMAL.0);
                }
                self.clear_code();
            }
            (Some(MailItem::Close), _) => self.clear_code(),
            (Some(_), _) => {}
            (None, _) => return false,
        }
        self.update_widget_hover();
        true
    }

    fn clear_code(&mut self) {
        // SAFETY: the island's own window and timer.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_CODE);
        }
        self.dispatch(IslandEvent::SetMail(None));
        self.update_widget_hover();
    }

    /// Gmail is switched on or off in Settings, or what it shows changed.
    /// Once on, it runs only for a connected account (connecting starts it).
    fn set_gmail(&mut self, mail: &islet_core::config::MailConfig) {
        self.mail = mail.clone();
        if !mail.gmail_codes {
            if self.gmail.take().is_some() || self.state.mail.is_some() {
                self.clear_code();
            }
            return;
        }
        if let Some(gmail) = &self.gmail {
            gmail.set_filter(mail);
        } else if self.demo.is_none() {
            let dir = crate::paths::Paths::discover().config_dir;
            if crate::gmail::Gmail::saved(&dir) {
                self.gmail = Some(crate::gmail::Gmail::start(self.hwnd, dir, mail.clone()));
            }
        }
    }

    /// The Gmail worker, started if need be.
    fn gmail_worker(&mut self) -> &crate::gmail::Gmail {
        let dir = crate::paths::Paths::discover().config_dir;
        let (hwnd, mail) = (self.hwnd, self.mail.clone());
        self.gmail.get_or_insert_with(|| crate::gmail::Gmail::start(hwnd, dir, mail))
    }

    fn show_mail(&mut self, card: islet_core::otp::MailCard, visible_ms: u32) {
        self.dispatch(IslandEvent::SetMail(Some(card)));
        // SAFETY: the island's own window and timer.
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_CODE, visible_ms, None);
        }
        self.update_widget_hover();
    }

    fn on_gmail(&mut self) {
        let Some(gmail) = &self.gmail else { return };
        for news in gmail.take() {
            use islet_core::otp::{MailBody, MailCard};
            match news {
                crate::gmail::News::Code { code, from, account } => {
                    if self.mail.gmail_codes {
                        let card = MailCard { from, account, body: MailBody::Code { code, copied: false } };
                        self.show_mail(card, islet_core::otp::VISIBLE_MS);
                    }
                }
                crate::gmail::News::Email { from, subject, link, account } => {
                    // A code still to copy keeps its place.
                    let waiting = self.state.mail.as_ref().is_some_and(MailCard::is_waiting_code);
                    if self.mail.gmail_codes && !waiting {
                        let card = MailCard { from, account, body: MailBody::Message { subject, link } };
                        self.show_mail(card, islet_core::otp::MESSAGE_MS);
                    }
                }
                crate::gmail::News::Connected(email) => {
                    let what = if self.mail.show == islet_core::config::MailShow::Codes { "Codes" } else { "Mail" };
                    self.notify("Gmail connected", &format!("{what} to {email} will show here"));
                }
                crate::gmail::News::ConnectFailed(why) => self.notify("Couldn't connect Gmail", why),
                crate::gmail::News::SignedOut => {}
                crate::gmail::News::Expired(email) => {
                    let who = if email.is_empty() { "Gmail".to_owned() } else { email };
                    self.notify(&format!("{who} signed out"), "Connect it again in Onyx Settings, Widgets");
                }
            }
        }
    }

    /// A point on the lens toolbar, in its own logical pixels.
    fn lens_point(&self, point: POINT) -> Option<(f32, f32)> {
        if self.state.lens.is_none() || self.traveling || self.fullscreen_hidden {
            return None;
        }
        let top = self.effective_anchor_top();
        // Two rows are taller than a compact pill, so the island's size
        // setting scales them like any opened card.
        let layout = self.customized_layout(self.state.layout(), top);
        let main = self.target_frame(layout, top).main;
        let dpi = self.dpi as f32 / 96.0;
        let (x, y) = (point.x as f32 / dpi, point.y as f32 / dpi);
        main.contains(x, y).then_some((
            (x - main.x) / layout.content_scale,
            (y - main.y) / layout.content_scale,
        ))
    }

    /// Onyx Lens opened, changed its tools, or closed.
    fn on_lens_report(&mut self, wparam: WPARAM, lparam: LPARAM) {
        let thread = lparam.0 as u32;
        // Only the lens's own reports: any app can post this message.
        let Some(lens) = self.lens.as_mut().filter(|lens| lens.owns_thread(thread)) else {
            return;
        };
        lens.on_report(thread);
        let mut card = islet_core::lens::unpack(wparam.0);
        if self.preview.is_some() || self.preview_pending.is_some() {
            // In Settings' preview the island is no toolbar (see WM_HOTKEY).
            card = None;
        }
        if card.is_some() && self.state.lens.is_none() {
            tracing::info!("lens opened: the island is its toolbar");
            // Above the lens's overlay, which opened after the island.
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
                        | SWP_NOACTIVATE,
                );
            }
        }
        self.set_lens_card(card);
    }

    fn set_lens_card(&mut self, card: Option<islet_core::lens::LensCard>) {
        if card.is_some() != self.state.lens.is_some() {
            // Opens from, and closes to, the resting pill.
            self.dispatch_hover(false);
        }
        // SAFETY: the island's own window and timer, from its thread.
        unsafe {
            if card.is_some() {
                SetTimer(Some(self.hwnd), TIMER_LENS_ALIVE, 1_000, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TIMER_LENS_ALIVE);
            }
        }
        self.dispatch(IslandEvent::SetLens(card));
        self.update_fullscreen();
        self.update_widget_hover();
    }

    /// Clicks anywhere on the lens toolbar stay on it; a button's goes to
    /// the lens.
    fn handle_lens_click(&mut self, lparam: LPARAM) -> bool {
        let Some(card) = self.state.lens else {
            return false;
        };
        let Some((x, y)) = self.lens_point(point_from_lparam(lparam)) else {
            return false;
        };
        if let (Some(index), Some(lens)) = (card.item_at(x, y).and_then(|item| item.index()), &self.lens) {
            lens.send_tool(index);
        }
        true
    }

    fn widget_hover_at(&self, point: POINT) -> Option<WidgetHover> {
        if let Some(card) = &self.state.mail {
            let (x, y) = self.code_point(point)?;
            return card.item_at(x, y).map(WidgetHover::Mail);
        }
        if let Some(card) = self.state.lens {
            let (x, y) = self.lens_point(point)?;
            return card.item_at(x, y).map(WidgetHover::Lens);
        }
        let (x, y) = self.widget_point(point)?;
        if let Some(islet_core::ContentCard::Tasks(card)) = self.state.primary_card().filter(|_| self.state.expanded) {
            return card.item_at(x, y).map(WidgetHover::Task);
        }
        if let Some(card) = self.state.search.as_ref().filter(|_| self.state.search_visible()) {
            return card.item_at(x, y).map(WidgetHover::Search);
        }
        if let Some(card) = self.state.lyrics.as_ref().filter(|_| self.state.lyrics_visible()) {
            return card.item_at(x, y, clock_now()).map(WidgetHover::Lyrics);
        }
        let calculator = matches!(
            self.state.primary_card(),
            Some(islet_core::ContentCard::Calculator(_))
        );
        if calculator {
            widgets::key_at(x, y).map(WidgetHover::Key)
        } else {
            None
        }
    }

    fn calculator_keyboard_available(&self) -> bool {
        self.state.expanded
            && !self.traveling
            && !self.fullscreen_hidden
            && self.preview_pending.is_none()
            && matches!(
                self.state.primary_card(),
                Some(
                    islet_core::ContentCard::Calculator(_)
                        | islet_core::ContentCard::Converter(_)
                        | islet_core::ContentCard::Tasks(_)
                        | islet_core::ContentCard::Search(_)
                )
            )
    }

    fn calculator_keyboard_active(&self) -> bool {
        self.calculator_keyboard_available()
            && unsafe { GetForegroundWindow() == self.hwnd && GetFocus() == self.hwnd }
    }

    fn update_calculator_activation(&mut self) {
        let accepts_focus = self.calculator_keyboard_available();
        if accepts_focus != self.calculator_accepts_focus {
            unsafe {
                let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
                let no_activate = WS_EX_NOACTIVATE.0 as isize;
                SetWindowLongPtrW(
                    self.hwnd,
                    GWL_EXSTYLE,
                    if accepts_focus {
                        style & !no_activate
                    } else {
                        style | no_activate
                    },
                );
            }
            self.calculator_accepts_focus = accepts_focus;
        }
    }

    fn focus_calculator(&mut self) {
        if !self.calculator_keyboard_available() {
            return;
        }
        unsafe {
            let previous = GetForegroundWindow();
            let activated = previous != self.hwnd && SetForegroundWindow(self.hwnd).as_bool();
            tracing::debug!(activated, foreground = ?GetForegroundWindow(), "calculator keyboard focus requested");
            if activated {
                self.calculator_return_focus =
                    IsWindow(Some(previous)).as_bool().then_some(previous);
                let _ = SetFocus(Some(self.hwnd));
            }
        }
    }

    fn release_calculator_focus(&mut self) {
        if let Some(previous) = self.calculator_return_focus.take() {
            tracing::debug!("calculator keyboard focus released");
            unsafe {
                if GetForegroundWindow() == self.hwnd && IsWindow(Some(previous)).as_bool() {
                    let _ = SetForegroundWindow(previous);
                }
            }
        }
    }

    fn set_widget_hover(&mut self, hover: Option<WidgetHover>) {
        if self.widget_hover != hover {
            self.widget_hover = hover;
            let _ = self.tx.send(RenderCommand::WidgetHover(hover));
        }
    }

    fn update_widget_hover(&mut self) {
        self.update_converter_hover();
        let mut point = POINT::default();
        let hover = if unsafe { GetCursorPos(&mut point) }.is_ok()
            && unsafe { ScreenToClient(self.hwnd, &mut point) }.as_bool()
        {
            self.widget_hover_at(point)
        } else {
            None
        };
        self.set_widget_hover(hover);
    }

    /// A click on the button of the opened notice.
    fn handle_notice_click(&mut self, lparam: LPARAM) -> bool {
        use islet_core::island::{notice_action_at, NoticeAction, NOTIFICATION};
        let Some(islet_core::ContentCard::Notification(card)) = self.state.primary_card() else {
            return false;
        };
        if card.action.is_none() || self.state.layout().main != NOTIFICATION {
            return false;
        }
        let Some((x, y)) = self.widget_point(point_from_lparam(lparam)) else {
            return false;
        };
        match notice_action_at(&card, x, y, NOTIFICATION.width, NOTIFICATION.height) {
            Some(NoticeAction::DownloadAiCleanup) => {
                self.start_ai_download();
                true
            }
            Some(NoticeAction::TaskDone(id)) => {
                self.tasks.complete(id);
                self.dispatch(IslandEvent::SetDone(None));
                self.refresh_tasks();
                true
            }
            Some(action @ (NoticeAction::StartBreak | NoticeAction::StartFocus)) => {
                self.tasks.start(if action == NoticeAction::StartBreak {
                    islet_core::tasks::FocusPhase::Break
                } else {
                    islet_core::tasks::FocusPhase::Focus
                });
                self.dispatch(IslandEvent::SetDone(None));
                self.refresh_tasks();
                true
            }
            Some(NoticeAction::ShowReceived) => {
                self.show_received();
                self.dispatch(IslandEvent::SetDone(None));
                true
            }
            None => false,
        }
    }

    /// Onyx Drop on or off: its server, and the "Send to iPhone" entry in
    /// File Explorer's right-click menu.
    fn set_onyx_drop(&mut self, enabled: bool) {
        if enabled == self.onyx_drop.is_some() {
            return;
        }
        crate::onyx_drop::set_context_menu(enabled);
        if !enabled {
            self.onyx_drop = None;
            return;
        }
        let dir = crate::paths::Paths::discover().config_dir;
        match crate::onyx_drop::OnyxDrop::start(self.hwnd, &dir) {
            Ok(server) => self.onyx_drop = Some(server),
            Err(error) => {
                tracing::warn!(%error, "Onyx Drop could not start");
                self.drop_notice(
                    "Onyx Drop couldn't start",
                    "Another app is using its network port".to_owned(),
                    islet_core::island::AlertLevel::Error,
                    false,
                );
            }
        }
    }

    fn drop_notice(&mut self, title: &str, body: String, level: islet_core::island::AlertLevel, show: bool) {
        self.dispatch(IslandEvent::SetDone(Some(NotificationCard {
            source: String::new(),
            title: title.to_owned(),
            body,
            level,
            icon: None,
            action: show.then_some(islet_core::island::NoticeAction::ShowReceived),
            progress: None,
            device: None,
        })));
    }

    /// Files chosen with "Send to iPhone": they wait for the phone.
    fn offer_to_phone(&mut self, paths: &[std::path::PathBuf]) {
        use islet_core::island::AlertLevel;
        let Some(server) = &self.onyx_drop else {
            self.drop_notice("Onyx Drop is off", "Turn it on in Settings".to_owned(), AlertLevel::Info, false);
            return;
        };
        if server.offer(paths) == 0 {
            self.drop_notice("Nothing to send", "Onyx Drop sends files, not folders".to_owned(), AlertLevel::Info, false);
            return;
        }
        let waiting = server.waiting();
        let files = if waiting == 1 { "1 file".to_owned() } else { format!("{waiting} files") };
        self.drop_notice(
            "Ready for your iPhone",
            format!("Run Onyx Drop on your iPhone to get {files}"),
            AlertLevel::Info,
            false,
        );
    }

    /// News from Onyx Drop: files from the phone, or files it took.
    fn on_onyx_drop(&mut self) {
        use islet_core::island::AlertLevel;
        let Some(server) = &self.onyx_drop else { return };
        let events: Vec<_> = server.events.try_iter().collect();
        for event in events {
            match event {
                crate::onyx_drop::Event::Received(path) => {
                    // Files a few seconds apart are one batch, one notice.
                    let now = std::time::Instant::now();
                    if self.drop_batch_at.is_none_or(|at| now.duration_since(at).as_secs_f64() > 10.0) {
                        self.drop_batch.clear();
                    }
                    self.drop_batch.push(path);
                    self.drop_batch_at = Some(now);
                    let title = match self.drop_batch.as_slice() {
                        [one] => one.file_name().map_or_else(|| "a file".to_owned(), |n| n.to_string_lossy().into_owned()),
                        many => format!("{} files", many.len()),
                    };
                    self.drop_notice(
                        &format!("From iPhone: {title}"),
                        "Saved to Downloads \u{203a} Onyx Drop".to_owned(),
                        AlertLevel::Success,
                        true,
                    );
                }
                crate::onyx_drop::Event::Sent { name, waiting } => {
                    let body = if waiting == 0 { name } else { format!("{name} \u{00b7} {waiting} more waiting") };
                    self.drop_notice("Sent to iPhone", body, AlertLevel::Success, false);
                }
            }
        }
    }

    /// Shows the files that just came from the phone in File Explorer.
    fn show_received(&self) {
        let folder = self
            .onyx_drop
            .as_ref()
            .map_or_else(crate::onyx_drop::received_folder, |server| server.folder().to_path_buf());
        if let [one] = self.drop_batch.as_slice() {
            if one.exists() && select_in_explorer(one) {
                return;
            }
        }
        // Our own folder (not a name from the phone) as a plain argument.
        let _ = std::process::Command::new("explorer.exe").arg(&folder).spawn();
    }

    /// Downloads the AI dictation model on a worker thread; its progress
    /// shows in the pill. Dictation uses it from the next one on.
    fn start_ai_download(&mut self) {
        if self.ai_downloading {
            return;
        }
        self.ai_downloading = true;
        let manager = islet_asr::ModelManager::new(crate::paths::Paths::discover().model_dir);
        let total = manager.addon_download_size(&islet_asr::AI_CLEANUP);
        self.ai_download_update(AiDownload::Progress { done: 0, total });
        let tx = self.dictation_tx.clone();
        let hwnd = self.hwnd.0 as isize;
        let post = move |update: AiDownload| {
            let _ = tx.send(UiUpdate::AiDownload(update));
            // SAFETY: a non-blocking post to the island window.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_DICTATION, WPARAM(0), LPARAM(0));
            }
        };
        let spawned = std::thread::Builder::new()
            .name("ai-download".to_owned())
            .spawn(move || {
                let cancel = std::sync::atomic::AtomicBool::new(false);
                let mut last = Instant::now();
                let result = manager
                    .download_addon(
                        &islet_asr::AI_CLEANUP,
                        &mut |progress| {
                            if last.elapsed().as_millis() >= 250 {
                                last = Instant::now();
                                post(AiDownload::Progress { done: progress.done, total: progress.total });
                            }
                        },
                        &cancel,
                    )
                    .map_err(|error| error.to_string());
                if let Err(error) = &result {
                    tracing::warn!(%error, "AI dictation download failed");
                }
                post(AiDownload::Finished(result));
            });
        if spawned.is_err() {
            self.ai_download_update(AiDownload::Finished(Err("Could not start the download.".to_owned())));
        }
    }

    fn ai_download_update(&mut self, update: AiDownload) {
        use islet_core::island::{AlertLevel, NoticeAction};
        const MB: u64 = 1024 * 1024;
        let card = match update {
            AiDownload::Progress { done, total } => NotificationCard {
                source: String::new(),
                title: "Getting AI dictation".to_owned(),
                body: format!("{} of {} MB \u{b7} {}%", done / MB, total / MB, (done * 100).checked_div(total).unwrap_or(0)),
                level: AlertLevel::Info,
                icon: None,
                action: None,
                progress: Some(if total == 0 { 0.0 } else { done as f32 / total as f32 }),
                device: None,
            },
            AiDownload::Finished(Ok(())) => {
                self.ai_downloading = false;
                NotificationCard {
                    source: String::new(),
                    title: "AI dictation is ready".to_owned(),
                    body: "Your next dictation is cleaned up on this PC.".to_owned(),
                    level: AlertLevel::Success,
                    icon: None,
                    action: None,
                    progress: None,
                    device: None,
                }
            }
            AiDownload::Finished(Err(error)) => {
                self.ai_downloading = false;
                NotificationCard {
                    source: String::new(),
                    title: "Download failed".to_owned(),
                    body: error,
                    level: AlertLevel::Error,
                    icon: None,
                    action: Some(NoticeAction::DownloadAiCleanup),
                    progress: None,
                    device: None,
                }
            }
        };
        self.dispatch(IslandEvent::SetDone(Some(card)));
    }

    fn handle_widget_click(&mut self, lparam: LPARAM) -> bool {
        let point = point_from_lparam(lparam);
        match self.widget_hover_at(point) {
            Some(WidgetHover::Key(key)) => {
                self.dispatch(IslandEvent::CalculatorKey(key));
                true
            }
            // Handled by `handle_code_click`, `handle_lens_click` and
            // `handle_lyrics_click`, which run first.
            Some(WidgetHover::Mail(_) | WidgetHover::Lens(_) | WidgetHover::Lyrics(_)) => false,
            Some(WidgetHover::Search(item)) => {
                match item {
                    islet_core::spotify::SearchItem::Close => {
                        // The player is much smaller than search: the
                        // pointer ends up off it. Give it a moment.
                        self.collapse_grace_until = Some(clock_now() + SEARCH_CLOSE_GRACE);
                        self.close_search();
                    }
                    islet_core::spotify::SearchItem::Field => self.focus_calculator(),
                    islet_core::spotify::SearchItem::Result(index) => self.play_result(index),
                }
                self.update_widget_hover();
                true
            }
            Some(WidgetHover::Task(item)) => {
                self.tasks.click(item);
                self.refresh_tasks();
                self.update_widget_hover();
                true
            }
            None => {
                self.widget_point(point).is_some()
                    && matches!(
                        self.state.primary_card(),
                        Some(islet_core::ContentCard::Calculator(_) | islet_core::ContentCard::Tasks(_))
                    )
            }
        }
    }

    fn media_duration(&self) -> Option<f64> {
        self.state
            .media
            .as_ref()
            .and_then(|media| media.timeline)
            .map(|timeline| timeline.duration)
            .filter(|duration| *duration > 0.0)
    }

    fn set_media_hover(&mut self, hover: Option<MediaHover>) {
        if self.media_hover != hover {
            self.media_hover = hover;
            let _ = self.tx.send(RenderCommand::MediaHover(hover));
        }
    }

    /// Reconcile on mouse movement, expansion, and the existing hover poll,
    /// including when the island moves under a stationary pointer.
    fn update_media_hover(&mut self) {
        self.update_widget_hover();
        let mut point = POINT::default();
        let hover = if !self.state.expanded || self.fullscreen_hidden || self.traveling {
            None
        } else if self.scrubbing {
            Some(MediaHover::Seek)
        } else if self.volume_dragging {
            Some(MediaHover::Volume)
        } else if unsafe { GetCursorPos(&mut point) }.is_ok()
            && unsafe { ScreenToClient(self.hwnd, &mut point) }.as_bool()
        {
            match self.state.primary_card() {
                Some(islet_core::ContentCard::Media(media)) => {
                    let layout = self.state.layout();
                    let layout = self.customized_layout(layout, self.effective_anchor_top());
                    let main = self.target_frame(layout, self.effective_anchor_top()).main;
                    let scale = self.dpi as f32 / 96.0;
                    expanded_hover_at(
                        (point.x as f32 / scale - main.x) / layout.content_scale,
                        (point.y as f32 / scale - main.y) / layout.content_scale,
                        main.width / layout.content_scale,
                        media
                            .timeline
                            .is_some_and(|timeline| timeline.duration > 0.0),
                        media.volume.is_some(),
                        !media.source.is_empty(),
                    )
                    // No lyrics, no button.
                    .filter(|hover| *hover != MediaHover::Lyrics || media.lyrics)
                    .filter(|hover| *hover != MediaHover::Previous || media.skips.previous)
                    .filter(|hover| *hover != MediaHover::Next || media.skips.next)
                    .filter(|hover| *hover != MediaHover::Spotify || media.spotify != islet_core::spotify::SpotifyPill::Hidden)
                }
                _ => None,
            }
        } else {
            None
        };
        self.set_media_hover(hover);
    }

    fn set_scrub(&mut self, scrub: Option<f32>) {
        if let Some(mut media) = self.state.media.clone() {
            media.scrub = scrub;
            self.dispatch(IslandEvent::SetMedia(Some(media)));
        }
    }

    fn finish_scrub(&mut self, commit: bool) {
        self.scrubbing = false;
        unsafe {
            let _ = ReleaseCapture();
        }
        let fraction = self.state.media.as_ref().and_then(|media| media.scrub);
        match fraction {
            Some(fraction) if commit && self.media_duration().is_some() => {
                self.media_action(MediaAction::Seek(fraction));
            }
            _ => self.set_scrub(None),
        }
        self.update_media_hover();
    }

    /// Moves the slider and the system volume together; the worker writes the
    /// device on its own thread.
    fn set_volume(&mut self, value: f32) {
        let value = value.clamp(0.0, 1.0);
        if self.demo.is_none() {
            if let Some(handle) = &self.volume {
                handle.set(value);
            }
        }
        if let Some(mut media) = self.state.media.clone() {
            if media.volume != Some(value) {
                media.volume = Some(value);
                self.dispatch(IslandEvent::SetMedia(Some(media)));
            }
        }
    }

    fn finish_volume(&mut self) {
        self.volume_dragging = false;
        unsafe {
            let _ = ReleaseCapture();
        }
        self.update_media_hover();
    }

    /// Follows volume changes made elsewhere (media keys, the Windows mixer)
    /// while the player is on screen. Nothing is polled while it is hidden.
    fn sync_volume(&mut self) {
        if self.volume_dragging || self.demo.is_some() {
            return;
        }
        let Some(handle) = &self.volume else {
            return;
        };
        if !self.state.expanded
            || !matches!(
                self.state.primary_card(),
                Some(islet_core::ContentCard::Media(_))
            )
        {
            return;
        }
        handle.refresh();
        let Some(value) = handle.read() else {
            return;
        };
        if let Some(mut media) = self.state.media.clone() {
            if media.volume != Some(value) {
                media.volume = Some(value);
                self.dispatch(IslandEvent::SetMedia(Some(media)));
            }
        }
    }

    /// A music control said to the assistant. "Play" and "pause" only act
    /// when they would change something, unlike the toggle they share.
    fn voice_media(&mut self, verb: islet_core::command::MediaVerb) {
        use islet_core::command::MediaVerb;
        let playing = self.state.media.as_ref().is_some_and(|media| media.playing);
        let action = match verb {
            MediaVerb::Next => Some(MediaAction::Next),
            MediaVerb::Previous => Some(MediaAction::Previous),
            MediaVerb::PlayPause => Some(MediaAction::PlayPause),
            MediaVerb::Play => (!playing).then_some(MediaAction::PlayPause),
            MediaVerb::Pause => playing.then_some(MediaAction::PlayPause),
        };
        if let Some(action) = action {
            self.media_action(action);
        }
    }

    /// Sends a transport command and updates the card optimistically, so
    /// the island reacts before the app reports back.
    fn media_action(&mut self, action: MediaAction) {
        if action == MediaAction::Spotify {
            self.spotify_pill_clicked();
            return;
        }
        if action == MediaAction::Lyrics {
            let found = matches!(self.state.primary_card(), Some(islet_core::ContentCard::Media(media)) if media.lyrics);
            if found && self.state.media.is_some() {
                self.lyrics_open = true;
                self.lyrics_scroll = None;
                self.set_media_hover(None);
                self.dispatch_all([]);
            }
            return;
        }
        if action == MediaAction::OpenApp {
            self.open_current_media_app();
            return;
        }
        let skips = self.state.media.as_ref().map(|media| media.skips).unwrap_or_default();
        if (action == MediaAction::Previous && !skips.previous) || (action == MediaAction::Next && !skips.next) {
            return;
        }
        let Some(mut media) = self.state.media.clone() else {
            // The opened island is showing the remembered song.
            self.remembered_action(action);
            return;
        };
        let now = clock_now();
        let command = match action {
            MediaAction::Previous => MediaCommand::Previous,
            MediaAction::Next => MediaCommand::Next,
            MediaAction::PlayPause => {
                if let Some(timeline) = &mut media.timeline {
                    timeline.position = timeline.position_at(now, media.playing);
                    timeline.sampled_at = now;
                }
                media.playing = !media.playing;
                MediaCommand::TogglePlayPause
            }
            MediaAction::Seek(fraction) => {
                let Some(timeline) = &mut media.timeline else {
                    return;
                };
                timeline.position = f64::from(fraction) * timeline.duration;
                timeline.sampled_at = now;
                MediaCommand::Seek(timeline.position)
            }
            MediaAction::OpenApp | MediaAction::Lyrics | MediaAction::Spotify => unreachable!(),
        };
        media.scrub = None;
        if let (Some(service), Some(info)) = (&self.media, self.focused_media()) {
            service.send(&info.app_id, command);
        }
        self.dispatch(IslandEvent::SetMedia(Some(media)));
    }

    /// Asks once for the icon of each app that plays (and the remembered
    /// one), for the music card's round button.
    fn want_source_icons(&mut self) {
        if self.demo.is_some() {
            return;
        }
        let hwnd = self.hwnd;
        let icons = self.source_icons.get_or_insert_with(|| crate::source_icon::SourceIcons::new(hwnd));
        for info in &self.last_media {
            icons.want(&info.source, &info.app_id);
        }
        if let Some(remembered) = &self.remembered {
            icons.want(&remembered.card.source, &remembered.app_id);
        }
    }

    fn set_bluetooth(&mut self, on: bool) {
        if on == self.bluetooth.is_some() {
            return;
        }
        self.bluetooth = on.then(|| crate::bluetooth::Bluetooth::start(self.hwnd));
        if !on {
            self.dispatch(IslandEvent::SetAudioDevice(None));
        }
    }

    /// Earbuds connected, left or ran low: a notice with their battery.
    fn on_bluetooth(&mut self) {
        use crate::bluetooth::News;
        let Some(bluetooth) = &self.bluetooth else { return };
        let (news, current) = bluetooth.take();
        let mut events = vec![IslandEvent::SetAudioDevice(current)];
        // Only the latest says anything (a quick reconnect is one notice).
        if let Some(last) = news.into_iter().last() {
            let (name, body, badge) = match last {
                News::Connected { name, badge } => (name, "Connected".to_owned(), badge),
                News::Disconnected { name, badge } => (name, "Disconnected".to_owned(), badge),
                News::Low { name, badge } => {
                    let body = format!("Battery low \u{b7} {}%", badge.battery.unwrap_or(0));
                    (name, body, badge)
                }
            };
            events.push(IslandEvent::SetDone(Some(NotificationCard {
                source: String::new(),
                title: name,
                body,
                level: islet_core::island::AlertLevel::Info,
                icon: None,
                action: None,
                progress: None,
                device: Some(badge),
            })));
        }
        self.dispatch_all(events);
    }

    /// What the music card's Spotify pill offers: connecting while
    /// Spotify plays and Onyx is not connected, search once connected with
    /// Premium, nothing for a free account. Spotify's worker starts the
    /// first time Spotify plays, or a saved sign-in has music to search.
    fn sync_spotify_pill(&mut self) -> bool {
        use islet_core::spotify::SpotifyPill;
        if !self.spotify_enabled || self.demo.is_some() {
            return self.state.spotify_pill != SpotifyPill::Hidden
                && self.reduce_one(IslandEvent::SetSpotifyPill(SpotifyPill::Hidden));
        }
        let spotify_plays = self.last_media.iter().any(|info| info.source == "Spotify");
        if self.spotify.is_none() && self.state.media.is_some() {
            // The disk is asked once, not on every event: a key is only
            // saved by a sign-in, which needs the worker running.
            let saved = *self.spotify_key_saved.get_or_insert_with(|| {
                crate::spotify::Spotify::saved(&crate::paths::Paths::discover().config_dir)
            });
            if spotify_plays || saved {
                let dir = crate::paths::Paths::discover().config_dir;
                self.spotify = Some(crate::spotify::Spotify::start(self.hwnd, dir));
            }
        }
        let pill = match self.spotify.as_ref().map(crate::spotify::Spotify::account) {
            Some(crate::spotify::Account::Premium) => SpotifyPill::Search,
            Some(crate::spotify::Account::Disconnected | crate::spotify::Account::Connecting) => SpotifyPill::Connect,
            _ => SpotifyPill::Hidden,
        };
        self.state.spotify_pill != pill && self.reduce_one(IslandEvent::SetSpotifyPill(pill))
    }

    fn spotify_pill_clicked(&mut self) {
        use islet_core::spotify::SpotifyPill;
        match self.state.spotify_pill {
            SpotifyPill::Search => self.open_search(),
            SpotifyPill::Connect => {
                let Some(spotify) = &self.spotify else { return };
                // A second click while waiting opens the sign-in page again.
                spotify.connect();
                self.notify("Connect Spotify", "Finish signing in in your browser");
            }
            SpotifyPill::Hidden => {}
        }
    }

    fn notify(&mut self, title: &str, body: &str) {
        self.dispatch(IslandEvent::SetDone(Some(NotificationCard {
            source: String::new(),
            title: title.to_owned(),
            body: body.to_owned(),
            level: islet_core::island::AlertLevel::Info,
            icon: None,
            action: None,
            progress: None,
            device: None,
        })));
    }

    fn open_search(&mut self) {
        if self.state.spotify_pill != islet_core::spotify::SpotifyPill::Search {
            return;
        }
        let card = self.state.search.clone().unwrap_or_default();
        self.set_media_hover(None);
        self.set_widget_hover(None);
        self.dispatch(IslandEvent::SetSearch(Some(islet_core::spotify::SearchCard { typing: true, ..card })));
        self.focus_calculator();
    }

    fn close_search(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_SPOTIFY_SEARCH);
        }
        self.set_widget_hover(None);
        self.dispatch(IslandEvent::SetSearch(None));
        self.update_media_hover();
    }

    /// Changes the query; the search runs once typing pauses.
    fn edit_search(&mut self, change: impl FnOnce(&mut islet_core::spotify::SearchCard) -> bool) {
        use islet_core::spotify::SearchStatus;
        let Some(mut card) = self.state.search.clone() else { return };
        if !change(&mut card) {
            return;
        }
        let empty = card.query.trim().is_empty();
        card.status = if empty { SearchStatus::Empty } else { SearchStatus::Searching };
        if empty {
            card.results.clear();
        }
        card.starting = None;
        self.dispatch(IslandEvent::SetSearch(Some(card)));
        unsafe {
            if empty {
                let _ = KillTimer(Some(self.hwnd), TIMER_SPOTIFY_SEARCH);
            } else {
                SetTimer(Some(self.hwnd), TIMER_SPOTIFY_SEARCH, SPOTIFY_SEARCH_PAUSE_MS, None);
            }
        }
    }

    fn run_search(&mut self) {
        let Some(card) = &self.state.search else { return };
        let query = card.query.trim().to_owned();
        if let (Some(spotify), false) = (&self.spotify, query.is_empty()) {
            spotify.search(&query);
        }
    }

    fn play_result(&mut self, index: usize) {
        let Some(mut card) = self.state.search.clone() else { return };
        let Some(result) = card.results.get(index) else { return };
        if let Some(spotify) = &self.spotify {
            spotify.play(&result.uri);
        }
        card.starting = Some(index);
        self.dispatch(IslandEvent::SetSearch(Some(card)));
    }

    /// Spotify's news: sign-in, results and covers, a song started.
    fn on_spotify(&mut self) {
        use crate::spotify::News;
        use islet_core::spotify::SearchStatus;
        let news = self.spotify.as_ref().map(crate::spotify::Spotify::take).unwrap_or_default();
        for item in news {
            match item {
                News::Connected { premium: true } => self.notify("Spotify connected", "Search and play from the music card"),
                News::Connected { premium: false } => {
                    self.notify("Spotify connected", "Playing from Onyx needs Premium");
                }
                News::ConnectFailed(why) => self.notify("Spotify wasn't connected", why),
                News::Results { query, results } => {
                    let Some(mut card) = self.state.search.clone().filter(|card| card.query.trim() == query) else { continue };
                    card.status = if results.is_empty() { SearchStatus::NoResults } else { SearchStatus::Results };
                    card.results = results;
                    card.starting = None;
                    self.dispatch(IslandEvent::SetSearch(Some(card)));
                }
                News::SearchFailed { query } => {
                    let Some(mut card) = self.state.search.clone().filter(|card| card.query.trim() == query) else { continue };
                    card.status = SearchStatus::Failed;
                    self.dispatch(IslandEvent::SetSearch(Some(card)));
                }
                News::Art { uri, art } => {
                    let Some(mut card) = self.state.search.clone() else { continue };
                    for result in card.results.iter_mut().filter(|result| result.uri == uri) {
                        result.art = Some(art.clone());
                    }
                    self.dispatch(IslandEvent::SetSearch(Some(card)));
                }
                News::Played { uri } => {
                    // Back to the player, which shows the song as it starts.
                    if self.state.search.as_ref().is_some_and(|card| card.results.iter().any(|result| result.uri == uri)) {
                        self.close_search();
                    }
                }
                News::PlayFailed { why, .. } => {
                    if let Some(mut card) = self.state.search.clone() {
                        card.starting = None;
                        self.dispatch(IslandEvent::SetSearch(Some(card)));
                    }
                    self.notify("Couldn't play that", why);
                }
            }
        }
        // The account may have changed (connected, signed out).
        self.dispatch_all([]);
    }

    /// Looks the playing song's lyrics up as it starts (the answer is kept
    /// for the view), so the lyrics button shows only when there are some.
    fn sync_lyrics_found(&mut self) -> bool {
        use islet_core::lyrics::LyricsBody;
        let found = match (self.state.media.as_ref(), self.demo.is_some()) {
            (Some(media), false) if !media.title.is_empty() => {
                let song = crate::lyrics::Song { title: media.title.clone(), artist: media.artist.clone() };
                let duration = media.timeline.map_or(0.0, |timeline| timeline.duration);
                let hwnd = self.hwnd;
                let lookups = self.lyrics.get_or_insert_with(|| crate::lyrics::Lyrics::new(hwnd));
                matches!(lookups.get(&song, duration), LyricsBody::Synced(_) | LyricsBody::Plain(_))
                    .then_some((song.title, song.artist))
            }
            _ => None,
        };
        self.state.lyrics_found != found && self.reduce_one(IslandEvent::SetLyricsFound(found))
    }

    /// Keeps the lyrics view in step with the player (its song, play state
    /// and position, and the words once found). Returns whether the island
    /// changed. It closes when the player goes away.
    fn sync_lyrics(&mut self) -> bool {
        let mut changed = false;
        if self.lyrics_open && self.state.media.is_none() {
            // The music stopped: the lyrics go, and the pill they held
            // open closes unless the pointer is on it.
            self.lyrics_open = false;
            if self.state.expanded && !self.state.pointer_inside {
                changed |= self.reduce_one(IslandEvent::SetExpanded(false));
            }
        }
        let card = if self.lyrics_open { self.lyrics_card() } else { None };
        if !self.lyrics_open {
            self.lyrics_scroll = None;
            self.lyrics_song = None;
        }
        (self.state.lyrics != card && self.reduce_one(IslandEvent::SetLyrics(card))) | changed
    }

    fn lyrics_card(&mut self) -> Option<islet_core::lyrics::LyricsCard> {
        let media = self.state.media.clone()?;
        let song = crate::lyrics::Song { title: media.title.clone(), artist: media.artist.clone() };
        if self.lyrics_song.as_ref() != Some(&song) {
            // A new song starts at its first line.
            self.lyrics_scroll = None;
            self.lyrics_song = Some(song.clone());
        }
        let duration = media.timeline.map_or(0.0, |timeline| timeline.duration);
        let hwnd = self.hwnd;
        let lookups = self.lyrics.get_or_insert_with(|| crate::lyrics::Lyrics::new(hwnd));
        let body = lookups.get(&song, duration);
        Some(islet_core::lyrics::LyricsCard {
            title: media.title,
            artist: media.artist,
            art: media.art,
            accent: media.accent,
            playing: media.playing,
            timeline: media.timeline,
            body,
            scroll: self.lyrics_scroll,
            search: self.state.spotify_pill == islet_core::spotify::SpotifyPill::Search,
            skips: media.skips,
        })
    }

    /// The wheel on the lyrics view: the lines move by `by` pixels, and
    /// follow the song again a few seconds after.
    fn scroll_lyrics(&mut self, by: f32) {
        let Some(card) = &self.state.lyrics else { return };
        let Some(scroll) = card.scrolled(by, clock_now()) else { return };
        let synced = matches!(card.body, islet_core::lyrics::LyricsBody::Synced(_));
        self.lyrics_scroll = Some(scroll);
        if synced {
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_LYRICS_FOLLOW, LYRICS_FOLLOW_MS, None);
            }
        }
        if self.sync_lyrics() {
            self.send_snapshot();
        }
        self.update_widget_hover();
    }

    /// A click on the lyrics view: close it, play from a line, or the
    /// playback controls.
    fn handle_lyrics_click(&mut self, lparam: LPARAM) -> bool {
        use islet_core::lyrics::{LyricsBody, LyricsItem};
        if !self.state.lyrics_visible() {
            return false;
        }
        let Some(card) = self.state.lyrics.clone() else { return false };
        let Some((x, y)) = self.widget_point(point_from_lparam(lparam)) else { return false };
        let now = clock_now();
        match card.item_at(x, y, now) {
            Some(LyricsItem::Close) => {
                // Back to the music player, still open.
                self.lyrics_open = false;
                self.set_widget_hover(None);
                self.dispatch_all([]);
                self.update_media_hover();
            }
            Some(LyricsItem::Search) => self.open_search(),
            Some(LyricsItem::PlayPause) => self.media_action(MediaAction::PlayPause),
            Some(LyricsItem::Previous) => self.media_action(MediaAction::Previous),
            Some(LyricsItem::Next) => self.media_action(MediaAction::Next),
            Some(LyricsItem::Bar) => {
                if let Some(fraction) = card.bar_fraction(x, y, false) {
                    self.media_action(MediaAction::Seek(fraction));
                }
            }
            Some(LyricsItem::Line(index)) => {
                let duration = card.timeline.map_or(0.0, |timeline| timeline.duration);
                if let (Some(time), true) = (card.line_time(index), duration > 0.0) {
                    // Back to following, from that line.
                    self.lyrics_scroll = None;
                    unsafe {
                        let _ = KillTimer(Some(self.hwnd), TIMER_LYRICS_FOLLOW);
                    }
                    self.media_action(MediaAction::Seek((time / duration) as f32));
                }
            }
            None => {
                // A failed lookup is tried again on a click.
                if card.body == LyricsBody::Unavailable {
                    if let (Some(lookups), Some(song)) = (&mut self.lyrics, &self.lyrics_song) {
                        lookups.retry(song, card.timeline.map_or(0.0, |timeline| timeline.duration));
                    }
                    if self.sync_lyrics() {
                        self.send_snapshot();
                    }
                }
            }
        }
        self.update_widget_hover();
        true
    }

    /// A control on the remembered song. A player still open in the
    /// background (paused, so no longer on the island) takes the command
    /// directly; a closed app is opened and play is pressed once its session
    /// appears; a closed browser has no tab to return to, so the song is
    /// looked up on YouTube Music instead.
    fn remembered_action(&mut self, action: MediaAction) {
        let remembered_app = self.remembered.as_ref().map(|r| r.app_id.clone());
        // Only the remembered song's own player: another app with a media
        // session (WhatsApp voice notes, say) must never be started instead.
        let live = remembered_app
            .as_deref()
            .and_then(|app| self.last_media.iter().find(|info| info.app_id == app))
            .map(|info| info.app_id.clone());
        let command = match action {
            MediaAction::PlayPause => Some(MediaCommand::TogglePlayPause),
            MediaAction::Next => Some(MediaCommand::Next),
            MediaAction::Previous => Some(MediaCommand::Previous),
            MediaAction::Seek(_) | MediaAction::OpenApp | MediaAction::Lyrics | MediaAction::Spotify => None,
        };
        if let Some(app) = &live {
            match (command, &self.media) {
                (Some(command), Some(service)) => service.send(app, command),
                _ if action == MediaAction::OpenApp => self.open_current_media_app(),
                _ => {}
            }
            return;
        }
        if !matches!(action, MediaAction::PlayPause | MediaAction::OpenApp) {
            return;
        }
        let Some(remembered) = &self.remembered else {
            return;
        };
        let card = &remembered.card;
        if action == MediaAction::PlayPause && is_browser(&remembered.app_id, &card.source) {
            let query = format!("{} {}", card.title, card.artist);
            shell_execute(&format!(
                "https://music.youtube.com/search?q={}",
                url_encode(query.trim())
            ));
            return;
        }
        open_media_source(&remembered.app_id, &card.source);
        if action == MediaAction::PlayPause {
            self.resume_pending = Some((remembered.app_id.clone(), Instant::now()));
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_RESUME, 1_000, None);
            }
        }
    }

    fn open_current_media_app(&self) {
        if let Some(info) = self.focused_media() {
            open_media_source(&info.app_id, &info.source);
        } else if let Some(remembered) = &self.remembered {
            open_media_source(&remembered.app_id, &remembered.card.source);
        }
    }

    /// Runs the poll timer only while something needs it, so an idle island
    /// has no UI-thread wakeups.
    fn update_poll_timer(&mut self) {
        let wanted = if self.state.pointer_inside && !self.fullscreen_hidden {
            Some(POLL_HOVER_MS)
        } else if self.follow_cursor && self.preview.is_none() {
            Some(POLL_FOLLOW_MS)
        } else {
            None
        };
        if wanted == self.poll_interval {
            return;
        }
        unsafe {
            match wanted {
                Some(interval) => {
                    SetTimer(Some(self.hwnd), TIMER_POLL, interval, None);
                }
                None => {
                    let _ = KillTimer(Some(self.hwnd), TIMER_POLL);
                }
            }
        }
        self.poll_interval = wanted;
    }

    /// Registers as a shell appbar purely to receive `ABN_FULLSCREENAPP`.
    /// No `ABM_SETPOS` is sent, so no screen space is reserved.
    fn register_appbar(&mut self) {
        let mut data = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uCallbackMessage: WM_APP_APPBAR,
            ..APPBARDATA::default()
        };
        self.appbar = unsafe { SHAppBarMessage(ABM_NEW, &mut data) } != 0;
        if !self.appbar {
            tracing::warn!("could not register for full-screen notifications");
        }
    }

    fn unregister_appbar(&mut self) {
        if !self.appbar {
            return;
        }
        let mut data = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            ..APPBARDATA::default()
        };
        unsafe {
            SHAppBarMessage(ABM_REMOVE, &mut data);
        }
        self.appbar = false;
    }

    fn on_fullscreen_notification(&mut self, opened: bool) {
        if self.preview.is_some() || !self.hide_in_fullscreen || self.demo.is_some() {
            return;
        }
        // The shell also reports the desktop and some maximized windows as
        // full-screen, so confirm before hiding.
        let _ = opened;
        self.update_fullscreen();
    }

    fn send_snapshot(&mut self) {
        if self.gesture.is_some() && (self.state.expanded || self.state.dictation.is_some()
            || self.state.needs_input.is_some() || self.state.done.is_some() || self.state.converter.is_some()) {
            self.gesture = None;
            unsafe { let _ = KillTimer(Some(self.hwnd), TIMER_GESTURE); let _ = ReleaseCapture(); }
            let _ = self.tx.send(RenderCommand::Pull(0.0, 0.0, false));
        }
        if self.preview.is_none() && self.preview_pending.is_none() {
            if self.relocating {
                // Sent once the window has moved.
                return;
            }
            let side = self.state.side();
            if side != self.window_side {
                if self.fullscreen_hidden || self.last_target.is_none_or(|target| !target.visible) {
                    // Nothing on screen to see go: move straight away.
                    self.window_side = side;
                    self.last_layout = None;
                    let _ = self.reposition_layout();
                } else {
                    // Sink into the edge, then move (see `finish_relocation`).
                    self.relocating = true;
                    self.begin_departure();
                    return;
                }
            }
        }

        self.update_calculator_activation();
        if !self.calculator_keyboard_available() {
            self.release_calculator_focus();
        }
        let customizing = self.preview_property(w!("IsletCustomize")) != 0;
        let preview_state = self.preview.map(|_| {
            let mut state = self.state.clone();
            state.tucked = false;
            if customizing {
                state.dictation = None;
                state.done = None;
                state.needs_input = None;
                state.running = None;
                state.expanded = true;
                if state.media.is_none() {
                    let mut media = demo_media();
                    media.title = "Your island".into();
                    media.artist = "Expanded preview".into();
                    media.source = String::new();
                    media.playing = false;
                    media.timeline = None;
                    media.volume = None;
                    state.media = Some(media);
                }
            }
            if state.content().primary.is_none() {
                state.running = Some(AgentCard {
                    project: "Onyx".into(),
                    activity: "Ready when you are".into(),
                    state: AgentState::Done,
                });
            }
            state
        });
        let display_state = preview_state.as_ref().unwrap_or(&self.state);
        let anchor_top = self.effective_anchor_top();
        let mut target = self.customized_layout(display_state.layout(), anchor_top);
        // The window is where the island is laid out (it only moves once
        // the pill has sunk into the edge); the settings preview is centred.
        target.side = if self.preview.is_some() { 0.0 } else { self.window_side };
        let content = display_state.content();
        if self
            .last_sent_anchor_top
            .is_some_and(|last| last != anchor_top)
        {
            // The region will grow to cover the whole path between the two
            // edges. Make the moving pill click-through until it arrives, so
            // that a tall transparent window never swallows clicks.
            self.set_click_through(true);
            self.traveling = true;
            self.release_calculator_focus();
        }
        self.last_sent_anchor_top = Some(anchor_top);
        self.generation = self.generation.wrapping_add(1);
        // Grow the region before the render thread starts moving, so no
        // frame of the morph is clipped. It shrinks again on WM_APP_SETTLED.
        if self.last_target != Some(target)
            || self.morph_box.is_some()
            || self.last_target_anchor_top != Some(anchor_top)
        {
            let previous_anchor = self.last_target_anchor_top.unwrap_or(anchor_top);
            let previous = self.morph_box.or_else(|| {
                self.last_target
                    .and_then(|last| self.target_frame(last, previous_anchor).bounds())
            });
            self.morph_box = match (previous, self.target_frame(target, anchor_top).bounds()) {
                (Some(previous), Some(next)) => Some(previous.union(next)),
                (previous, next) => previous.or(next),
            };
            self.last_target = Some(target);
            self.last_target_anchor_top = Some(anchor_top);
            self.update_region();
        } else {
            // The same shape, but the hot-CPU glow may have lit or gone out,
            // which changes how far past the pill the region must reach.
            self.update_region();
        }
        let command = RenderCommand::Snapshot {
            target,
            content: Box::new(content),
            anchor_top,
            generation: self.generation,
        };
        if self.tx.send(command).is_err() && !self.warned_disconnected {
            self.warned_disconnected = true;
            tracing::warn!("render thread is no longer accepting snapshots");
        }
        self.update_media_hover();
    }

    fn target_frame(
        &self,
        target: LayoutTarget,
        anchor_top: bool,
    ) -> islet_core::island::PillFrame {
        islet_core::island::arrange_on(
            target.main,
            target.bubble,
            target.gap,
            target.inset,
            self.pixel_width as f32 * 96.0 / self.dpi as f32,
            self.logical_height,
            if anchor_top { 0.0 } else { 1.0 },
            target.side,
        )
    }

    fn preview_property(&self, key: windows::core::PCWSTR) -> usize {
        self.preview.map_or(0, |anchor| unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetPropW(anchor, key).0 as usize
        })
    }

    fn customized_layout(&self, target: LayoutTarget, anchor_top: bool) -> LayoutTarget {
        let mode = self.preview_property(w!("IsletCustomize"));
        let top = if self.preview.is_some() && mode == 0 {
            self.anchor_top
        } else {
            anchor_top
        };
        let (margin, scale) = if mode != 0 {
            (
                self.preview_property(w!("IsletMargin")).saturating_sub(1) as f32 / 100.0,
                self.preview_property(w!("IsletScale")) as f32 / 1000.0,
            )
        } else {
            (
                if top {
                    self.appearance[0]
                } else {
                    self.appearance[1]
                },
                if top {
                    self.appearance[2]
                } else {
                    self.appearance[3]
                },
            )
        };
        target.customized(
            scale,
            if self.preview.is_some() && mode == 0 {
                0.0
            } else {
                margin
            },
            self.logical_height,
        )
    }

    /// The slim bar always docks at the bottom edge: at the top it would
    /// cover browser tabs and title bars. Dictation always shows at the
    /// bottom too, near where you type; a top island travels down as a
    /// droplet when it starts and back up when it ends.
    fn effective_anchor_top(&self) -> bool {
        if self.preview.is_some() {
            self.preview_property(w!("IsletCustomize")) != 2
        } else if self.state.lens.is_some() {
            // The lens's toolbar is at the top, wherever the island lives.
            true
        } else {
            self.anchor_top && !self.state.tucked && self.state.dictation.is_none()
        }
    }

    fn update_region(&mut self) {
        let scale = self.dpi as f32 / 96.0;
        let region = if let Some(morph) = self.morph_box {
            WindowRegion::Box(scale_rect(morph.inflate(REGION_MORPH_MARGIN_DP), scale))
        } else {
            let target = self.last_target.unwrap_or(LayoutTarget::HIDDEN);
            let anchor_top = self
                .last_target_anchor_top
                .unwrap_or_else(|| self.effective_anchor_top());
            let frame = self.target_frame(target, anchor_top);
            match frame.bounds() {
                None => WindowRegion::Empty,
                Some(_) => WindowRegion::Exact {
                    main: scale_rect(frame.main, scale),
                    main_corner: frame.main_corner * scale,
                    bubble: frame
                        .bubble
                        .map(|bubble| (scale_rect(bubble, scale), frame.bubble_corner * scale)),
                    margin: if self.state.cpu_hot {
                        REGION_GLOW_MARGIN_DP
                    } else {
                        REGION_EDGE_MARGIN_DP
                    } * scale,
                },
            }
        };
        if self.region == Some(region) {
            return;
        }
        // SAFETY: plain GDI region calls on the UI thread that owns the
        // window. On success the system owns the region handle.
        unsafe {
            let handle = build_region(region);
            if SetWindowRgn(self.hwnd, Some(handle), true) == 0 {
                let _ = DeleteObject(handle.into());
                tracing::warn!(?region, "could not set island window region");
                return;
            }
        }
        self.region = Some(region);
    }

    fn arm_timer(&self, kind: TimerKind, after_ms: u32) {
        // Search was just closed from under the pointer: wait out the grace.
        let after_ms = match (kind, self.collapse_grace_until) {
            (TimerKind::HoverCollapse, Some(until)) => {
                let left = ((until - clock_now()) * 1000.0).ceil();
                if left > 0.0 { after_ms.max(left as u32) } else { after_ms }
            }
            _ => after_ms,
        };
        let id = match kind {
            TimerKind::HoverExpand => TIMER_HOVER_EXPAND,
            TimerKind::HoverCollapse => TIMER_HOVER_COLLAPSE,
            TimerKind::DoneExpiry => TIMER_DONE_EXPIRY,
            TimerKind::MediaPaused => TIMER_MEDIA_PAUSED,
            TimerKind::MediaCondense => TIMER_MEDIA_CONDENSE,
        };
        let result = unsafe { SetTimer(Some(self.hwnd), id, after_ms, None) };
        if result == 0 {
            tracing::warn!(?kind, "could not arm island timer");
        }
    }

    fn cancel_timer(&self, kind: TimerKind) {
        let id = match kind {
            TimerKind::HoverExpand => TIMER_HOVER_EXPAND,
            TimerKind::HoverCollapse => TIMER_HOVER_COLLAPSE,
            TimerKind::DoneExpiry => TIMER_DONE_EXPIRY,
            TimerKind::MediaPaused => TIMER_MEDIA_PAUSED,
            TimerKind::MediaCondense => TIMER_MEDIA_CONDENSE,
        };
        unsafe {
            let _ = KillTimer(Some(self.hwnd), id);
        }
    }

    fn on_timer(&mut self, id: usize) {
        match id {
            TIMER_TASKS => self.on_tasks_timer(),
            TIMER_SPOTIFY_SEARCH => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_SPOTIFY_SEARCH);
                }
                self.run_search();
            }
            TIMER_LYRICS_FOLLOW => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_LYRICS_FOLLOW);
                }
                self.lyrics_scroll = None;
                if self.sync_lyrics() {
                    self.send_snapshot();
                }
            }
            TIMER_CODE => {
                self.clear_code();
            }
            TIMER_LENS_ALIVE => {
                let gone = !self.lens.as_mut().is_some_and(|lens| lens.running());
                if gone || self.state.lens.is_none() {
                    if self.state.lens.is_some() {
                        tracing::info!("the lens ended with its overlay open");
                    }
                    self.set_lens_card(None);
                }
            }
            TIMER_LENS_CAPTURE => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_LENS_CAPTURE);
                }
                if let Some(lens) = &mut self.lens {
                    lens.show_to_capture();
                }
            }
            TIMER_GESTURE => {
                if self.gesture.is_some() {
                    self.move_gesture();
                    if unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(1) } >= 0 {
                        self.finish_gesture(true);
                    }
                } else {
                    unsafe { let _ = KillTimer(Some(self.hwnd), TIMER_GESTURE); }
                }
            }
            TIMER_HOVER_EXPAND => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_HOVER_EXPAND);
                }
                if self.gesture.is_none() { self.dispatch(IslandEvent::HoverExpandElapsed); }
            }
            TIMER_HOVER_COLLAPSE => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_HOVER_COLLAPSE);
                }
                self.dispatch(IslandEvent::HoverCollapseElapsed);
            }
            TIMER_DONE_EXPIRY => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_DONE_EXPIRY);
                }
                self.dispatch(IslandEvent::Tick { now: clock_now() });
            }
            TIMER_OCCLUSION => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_OCCLUSION);
                }
                self.occlusion_pending = false;
                self.update_fullscreen();
                self.update_tucked();
            }
            TIMER_EMPTY_CHECK => self.update_tucked(),
            TIMER_STATS => self.sample_stats(),
            TIMER_CLOCK => self.update_clock(),
            TIMER_RESUME => self.finish_resume(),
            TIMER_NIGHT_GREETING => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_NIGHT_GREETING);
                }
                let morning = self.state.night_greeting == Some(islet_core::island::NightGreeting::Morning);
                self.dispatch(IslandEvent::SetNightGreeting(None));
                let config = read_config(&self.shared);
                let night = &config.night_light;
                let (start, end) = (
                    islet_core::night_light::parse_time(&night.start).unwrap_or(20 * 60),
                    islet_core::night_light::parse_time(&night.end).unwrap_or(5 * 60),
                );
                let (title, body) = if morning {
                    ("Night light off", format!("Back on at {}", islet_core::night_light::display_time(start)))
                } else {
                    ("Night light on", format!("Warmer screen until {}", islet_core::night_light::display_time(end)))
                };
                self.dispatch(IslandEvent::SetDone(Some(NotificationCard {
                    source: String::new(),
                    title: title.to_owned(),
                    body,
                    level: islet_core::island::AlertLevel::Info,
                    icon: None,
                    action: None,
                    progress: None,
                    device: None,
                })));
            }
            TIMER_INTRO => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_INTRO);
                }
                self.state.intro = false;
                self.send_snapshot();
            }
            TIMER_MEDIA_PAUSED => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_MEDIA_PAUSED);
                }
                self.dispatch(IslandEvent::MediaPausedElapsed);
            }
            TIMER_MEDIA_CONDENSE => {
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), TIMER_MEDIA_CONDENSE);
                }
                self.dispatch(IslandEvent::MediaCondenseElapsed);
            }
            TIMER_POLL => self.poll(),
            TIMER_DEMO => self.demo_advance(),
            _ => {}
        }
    }

    fn poll(&mut self) {
        if self.follow_cursor {
            if let Err(error) = self.reposition() {
                tracing::warn!(%error, "could not follow monitor");
            }
        }
        if !self.fullscreen_hidden && !self.scrubbing {
            let inside = self.cursor_inside();
            let on_switcher = inside && self.cursor_on_media_bubble();
            if inside != self.state.pointer_inside || on_switcher != self.state.pointer_on_switcher
            {
                self.dispatch_hover(inside);
            }
        }
        self.sync_volume();
        self.update_media_hover();
        self.update_poll_timer();
    }

    fn track_mouse(&mut self) {
        if self.tracking_mouse {
            return;
        }
        let mut track = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: self.hwnd,
            dwHoverTime: 0,
        };
        if unsafe { TrackMouseEvent(&mut track) }.is_ok() {
            self.tracking_mouse = true;
        }
    }

    fn cursor_inside(&self) -> bool {
        if self.fullscreen_hidden {
            return false;
        }
        let mut point = POINT::default();
        if unsafe { GetCursorPos(&mut point) }.is_err() {
            return false;
        }
        if !unsafe { ScreenToClient(self.hwnd, &mut point) }.as_bool() {
            return false;
        }
        self.hit
            .lock()
            .map(|hit| hit.contains(point.x as f32, point.y as f32))
            .unwrap_or(false)
    }

    fn hit_test(&self, lparam: LPARAM) -> LRESULT {
        if self.fullscreen_hidden {
            return LRESULT(HTTRANSPARENT as isize);
        }
        let mut point = point_from_lparam(lparam);
        if !unsafe { ScreenToClient(self.hwnd, &mut point) }.as_bool() {
            return LRESULT(HTTRANSPARENT as isize);
        }
        let inside = self
            .hit
            .lock()
            .map(|hit| hit.contains(point.x as f32, point.y as f32))
            .unwrap_or(false);
        if inside {
            LRESULT(HTCLIENT as isize)
        } else {
            LRESULT(HTTRANSPARENT as isize)
        }
    }

    /// One line per dictation, when the pill should appear: everything that
    /// can keep it off screen. Holds no dictated text.
    fn log_dictation_visibility(&self) {
        let mut rect = windows::Win32::Foundation::RECT::default();
        let _ = unsafe { GetWindowRect(self.hwnd, &mut rect) };
        tracing::info!(
            window_visible = unsafe { IsWindowVisible(self.hwnd) }.as_bool(),
            window = ?(rect.left, rect.top, rect.right, rect.bottom),
            fullscreen_hidden = self.fullscreen_hidden,
            preview_attached = self.preview.is_some(),
            preview_pending = ?self.preview_pending.map(|next| next.is_some()),
            at_top = self.effective_anchor_top(),
            tucked = self.state.tucked,
            traveling = self.traveling,
            morphing = self.morph_box.is_some(),
            "dictation pill requested"
        );
    }

    fn begin_departure(&mut self) {
        self.release_calculator_focus();
        self.set_click_through(true);
        if let Some(target) = self.last_target {
            // As wide as during a drag: after a swipe to a corner the pill is
            // still springing back from the pull as it sinks, and a region of
            // just its resting shape would slice it in half.
            self.morph_box = self
                .target_frame(target, self.effective_anchor_top())
                .bounds()
                .map(|bounds| bounds.inflate(GESTURE_REGION_MARGIN_DP));
            self.update_region();
        }
        let _ = self.tx.send(RenderCommand::Suspend(false));
        let _ = self.tx.send(RenderCommand::Depart);
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_PREVIEW_HANDOFF, 900, None);
        }
    }

    /// The pill has sunk into the edge: move the window to where the island
    /// is now laid out and let the new shape well out of the edge there.
    fn finish_relocation(&mut self) {
        self.relocating = false;
        self.window_side = self.state.side();
        self.last_layout = None;
        self.last_target = None;
        self.last_sent_anchor_top = None;
        self.last_target_anchor_top = None;
        self.morph_box = None;
        let _ = self.reposition_layout();
        self.send_snapshot();
        let _ = self.tx.send(RenderCommand::Arrive);
        self.set_click_through(false);
        self.update_poll_timer();
    }

    fn detach_preview(&mut self) {
        if self.preview_pending == Some(None) {
            return;
        }
        if let Some(Some(pending)) = self.preview_pending {
            if self.preview != Some(pending) {
                unsafe {
                    let _ = RemovePropW(pending, w!("IsletPreviewAttached"));
                }
            }
        }
        self.preview_pending = Some(None);
        self.begin_departure();
    }

    fn refresh_preview(&mut self) {
        let Some(anchor) = self.preview else {
            return;
        };
        if !unsafe { IsWindow(Some(anchor)) }.as_bool() {
            self.preview = None;
            self.preview_pending = None;
            self.last_layout = None;
            let _ = self.reposition_layout();
            self.set_fullscreen_hidden(false);
            self.send_snapshot();
            let _ = self.tx.send(RenderCommand::Arrive);
            self.update_window_events();
            return;
        }
        let root = unsafe { GetAncestor(anchor, GA_ROOT) };
        // Keep an independent window: owning it across processes would destroy
        // the island if settings crashed. Match the settings z-order explicitly.
        if !preview_anchor_visible(anchor) {
            self.detach_preview();
            return;
        }
        self.set_fullscreen_hidden(false);
        let mut rect = windows::Win32::Foundation::RECT::default();
        if unsafe { GetWindowRect(anchor, &mut rect) }.is_err() {
            return;
        }
        let dpi = unsafe { GetDpiForWindow(root) }.max(96);
        let layout = WindowLayout {
            x: rect.left,
            y: rect.top,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
            dpi,
            anchor_top: true,
            logical_height: (rect.bottom - rect.top) as f32 * 96.0 / dpi as f32,
        };
        if self.last_layout == Some(layout) {
            self.align_preview_z_order(root);
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_NOTOPMOST),
                layout.x,
                layout.y,
                layout.width,
                layout.height,
                SWP_NOACTIVATE,
            );
        }
        self.align_preview_z_order(root);
        self.last_layout = Some(layout);
        self.dpi = dpi;
        self.pixel_width = layout.width as u32;
        self.pixel_height = layout.height as u32;
        self.logical_height = layout.logical_height;
        let _ = self.tx.send(RenderCommand::Resize {
            width: self.pixel_width,
            height: self.pixel_height,
            dpi: dpi as f32,
            logical_width: layout.width as f32 * 96.0 / dpi as f32,
            logical_height: self.logical_height,
        });
        self.region = None;
        self.update_region();
    }

    fn align_preview_z_order(&self, root: HWND) {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindow, GW_HWNDPREV, HWND_TOP, SWP_NOMOVE, SWP_NOSIZE,
        };
        let previous = unsafe { GetWindow(root, GW_HWNDPREV) }.unwrap_or(HWND_TOP);
        if previous != self.hwnd {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(previous),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                );
            }
        }
    }

    fn reposition(&mut self) -> WinResult<()> {
        self.reposition_layout()?;
        self.update_tucked();
        Ok(())
    }

    /// Places and sizes the window for the configured edge. At the top the
    /// window spans the whole work area, giving the renderer room to spring
    /// the pill to the bottom and back.
    fn reposition_layout(&mut self) -> WinResult<()> {
        if self.preview.is_some() {
            self.refresh_preview();
            return Ok(());
        }
        let config = read_config(&self.shared);
        let layout = compute_window_layout(&config, self.window_side)?;
        self.home_layout = Some(layout);
        // A new home edge alone moves nothing: the window is the same, and the
        // renderer glides the pill across to the other edge.
        if self.last_layout.is_some_and(|last| last.same_geometry(&layout)) {
            self.last_layout = Some(layout);
            return Ok(());
        }
        apply_window_layout(self.hwnd, layout)?;
        self.last_layout = Some(layout);
        self.dpi = layout.dpi;
        self.pixel_width = layout.width as u32;
        self.pixel_height = layout.height as u32;
        self.logical_height = layout.logical_height;
        let _ = self.tx.send(RenderCommand::Resize {
            width: self.pixel_width,
            height: self.pixel_height,
            dpi: layout.dpi as f32,
            logical_width: WINDOW_LOGICAL_WIDTH,
            logical_height: self.logical_height,
        });
        self.region = None;
        self.update_region();
        Ok(())
    }

    /// Extended style bit that makes the window invisible to the mouse.
    fn set_click_through(&self, click_through: bool) {
        // SAFETY: reading and writing this window's own extended style from
        // the thread that owns it.
        unsafe {
            let current = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            let flag = WS_EX_TRANSPARENT.0 as isize;
            let updated = if click_through {
                current | flag
            } else {
                current & !flag
            };
            if updated != current {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, updated);
            }
        }
    }

    fn set_fullscreen_hidden(&mut self, hidden: bool) {
        if hidden == self.fullscreen_hidden {
            return;
        }
        self.fullscreen_hidden = hidden;
        if hidden {
            self.release_calculator_focus();
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            let _ = self.tx.send(RenderCommand::Suspend(true));
            if let Ok(mut hit) = self.hit.lock() {
                *hit = HitRegion::default();
            }
        } else {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                // Back on top: a full-screen game makes its own window
                // topmost while the pill is away, and showing a window
                // keeps it where it was in the order, under the game.
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                        | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
                        | SWP_NOACTIVATE,
                );
            }
            let _ = self.tx.send(RenderCommand::Suspend(false));
            self.send_snapshot();
        }
        // No warm screen over a game or a full-screen video: their colours
        // are theirs (and games set their own gamma).
        if let Some(night_light) = &self.night_light {
            night_light.pause(hidden);
        }
        tracing::debug!(hidden, "full-screen visibility changed");
        self.update_poll_timer();
        self.update_loopback();
    }

    /// Why the island should hide for what is in front (`None`: it should
    /// not), for the log.
    fn should_hide_for_fullscreen(&self) -> Option<&'static str> {
        let foreground = unsafe { GetForegroundWindow() };
        if foreground.is_invalid() || foreground == self.hwnd || !is_app_window(foreground) {
            return None;
        }
        let mut rect = windows::Win32::Foundation::RECT::default();
        if unsafe { GetWindowRect(foreground, &mut rect) }.is_err() {
            return None;
        }
        let monitor = unsafe { MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST) };
        // A full-screen video on another screen leaves this one alone.
        if monitor != unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) } {
            return None;
        }
        let info = monitor_info(monitor)?;
        let monitor_rect = info.rcMonitor;
        let edges = [
            rect.left - monitor_rect.left,
            rect.top - monitor_rect.top,
            monitor_rect.right - rect.right,
            monitor_rect.bottom - rect.bottom,
        ];
        let covers = edges.iter().all(|edge| *edge <= 2);
        if !covers {
            return None;
        }
        // Exactly the monitor, with no frame: a browser's full-screen video,
        // a video player or a borderless game. Firefox, among others, does
        // not always make Windows report this as full-screen. A maximized
        // window overshoots the screen by its frame, or keeps its frame.
        let exact = edges.iter().all(|edge| edge.abs() <= 2);
        let style = unsafe { GetWindowLongW(foreground, GWL_STYLE) } as u32;
        let framed = style & (WS_CAPTION.0 | WS_THICKFRAME.0) != 0;
        let maximized = unsafe { IsZoomed(foreground) }.as_bool();
        if exact && (!framed || !maximized) {
            return Some("covers the screen without a frame");
        }
        // A maximized window spilling past the screen by its frame is an
        // ordinary window, whatever runs behind it. Windows' state below is
        // for the whole system: a game left running after an Alt+Tab keeps
        // reporting full-screen, and the pill would stay away over the
        // browser.
        if maximized && !exact {
            return None;
        }
        // Exclusive full-screen games, presentations and full-screen Store
        // apps (Media Player, Netflix) are reported by Windows itself.
        match unsafe { SHQueryUserNotificationState() }.ok() {
            Some(QUNS_RUNNING_D3D_FULL_SCREEN) => Some("Windows reports a full-screen game"),
            Some(QUNS_BUSY) => Some("Windows reports a full-screen app or presentation"),
            Some(QUNS_APP) => Some("Windows reports a full-screen Store app"),
            _ => None,
        }
    }

    /// Hides or shows the island for a full-screen app in front, when that
    /// setting is on. Called as windows come, go, move and take focus.
    fn update_fullscreen(&mut self) {
        if self.preview.is_some() {
            return;
        }
        if self.preview.is_some() || self.demo.is_some() {
            return;
        }
        // The lens's full-screen overlay never changes whether the island
        // shows: open on the island's screen, the island is its toolbar
        // (and must not blink out first); elsewhere, or over a full-screen
        // app the island made way for, it stays as it was.
        if self.hide_in_fullscreen && self.state.lens.is_none() {
            let foreground = unsafe { GetForegroundWindow() };
            if window_owner(foreground).1 == "onyx-lens.exe" {
                return;
            }
        }
        let reason = self
            .hide_in_fullscreen
            .then(|| self.should_hide_for_fullscreen())
            .flatten()
            .filter(|_| self.state.lens.is_none());
        if reason.is_some() != self.fullscreen_hidden {
            // Which program and why, never its window title.
            let foreground = unsafe { GetForegroundWindow() };
            let (class, exe) = window_owner(foreground);
            match reason {
                Some(reason) => tracing::info!(%exe, %class, reason, "island hidden for a full-screen window"),
                None => tracing::info!(%exe, %class, "island shown again"),
            }
        }
        self.set_fullscreen_hidden(reason.is_some());
    }

    fn demo_advance(&mut self) {
        let step = self.demo.as_ref().map_or(0, |demo| demo.step);
        // Debug: `ISLET_DEMO_STEPS=0,1` cycles only those looks (here: hidden
        // and music, to watch the island appear and disappear).
        let look = std::env::var("ISLET_DEMO_STEPS")
            .ok()
            .map(|list| {
                list.split(',')
                    .filter_map(|item| item.trim().parse::<usize>().ok())
                    .collect::<Vec<_>>()
            })
            .filter(|looks| !looks.is_empty())
            .map_or(step, |looks| looks[step % looks.len()]);
        let mut state = IslandState {
            calculator: self.state.calculator.clone(),
            stats: self.state.stats.clone(),
            widget: self.state.widget,
            idle_style: self.idle_style,
            expand_on: self.state.expand_on,
            ..IslandState::default()
        };
        match look % DEMO_STATES {
            0 => {}
            1 => state.media = Some(demo_media()),
            2 => {
                state.media = Some(demo_media());
                state.expanded = true;
            }
            3 => {
                state.media = Some(demo_media());
                state.running = Some(demo_agent());
            }
            4 => state.needs_input = Some(demo_needs_input()),
            5 => {
                state.needs_input = Some(demo_needs_input());
                state.expanded = true;
            }
            6 => state.dictation = Some(demo_dictation()),
            7 => state.done = Some(demo_done()),
            // The dictation pill's other looks. With no music behind them
            // the bars are white; 11 and 12 borrow a music colour.
            8 => state.dictation = Some(demo_dictation_as(DictationPhase::Loading, false)),
            9 => state.dictation = Some(demo_dictation_as(DictationPhase::Transcribing, false)),
            10 => state.dictation = Some(demo_dictation_as(DictationPhase::Recording, true)),
            11 => {
                state.last_music_accent = Some([224, 149, 94]);
                state.dictation = Some(demo_dictation_as(DictationPhase::Recording, true));
            }
            12 => {
                state.media = Some(demo_media());
                state.last_music_accent = Some([224, 149, 94]);
                state.dictation = Some(demo_dictation());
            }
            // Two players: the second waits in the bubble, and stays beside
            // the expanded one.
            13 => {
                state.media = Some(demo_media());
                state.other_media = Some(demo_browser_media());
            }
            14 => {
                state.media = Some(demo_media());
                state.other_media = Some(demo_browser_media());
                state.expanded = true;
            }
            // Music that has played a while: just art and bars.
            15 => {
                state.media = Some(demo_media());
                state.media_condensed = true;
            }
            16 => {
                state.running = Some(demo_agent());
                state.expanded = true;
            }
            _ => unreachable!(),
        }
        // Debug: every other step, glides down to the bottom edge.
        state.tucked = self.demo_dock && step % 2 == 1;
        self.state = state;
        if let Some(demo) = &mut self.demo {
            demo.step = demo.step.wrapping_add(1);
        }
        self.send_snapshot();
    }
}

impl Drop for IslandHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Opens File Explorer with `path` selected, through the shell rather than
/// a command line (a name from the phone could hold commas Explorer would
/// read as switches). Whether it worked.
fn select_in_explorer(path: &std::path::Path) -> bool {
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};
    let wide = windows::core::HSTRING::from(path.as_os_str());
    // SAFETY: the item list is made from a live wide string and freed after
    // the call; this thread has COM initialized (OLE, for file drops).
    unsafe {
        let item = ILCreateFromPathW(&wide);
        if item.is_null() {
            return false;
        }
        let shown = SHOpenFolderAndSelectItems(item, None, 0).is_ok();
        ILFree(Some(item));
        shown
    }
}

pub unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut IslandHost;
    if !pointer.is_null() {
        let host = unsafe { &mut *pointer };
        if let Some(result) = host.handle_message(hwnd, message, wparam, lparam) {
            return result;
        }
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn render_thread(
    config: RendererConfig,
    hit: Arc<Mutex<HitRegion>>,
    bars: Arc<BarLevels>,
    rx: Receiver<RenderCommand>,
    notify: isize,
) {
    let notify = HWND(notify as *mut _);
    // Tells the UI thread the shape stopped moving, so it can shrink the
    // window region. Content-only animation does not count as moving.
    let report_settled = |generation: usize| {
        // SAFETY: posting to a window owned by the UI thread is
        // non-blocking; a failure only delays the region shrink.
        unsafe {
            let _ = PostMessageW(Some(notify), WM_APP_SETTLED, WPARAM(generation), LPARAM(0));
        }
    };
    let mut renderer = match Renderer::new(config, Arc::clone(&hit), bars, clock_now()) {
        Ok(renderer) => renderer,
        Err(error) => {
            tracing::error!(%error, "could not create island renderer");
            if let Ok(mut hit) = hit.lock() {
                *hit = HitRegion::default();
            }
            return;
        }
    };

    let mut frame_log = std::env::var_os("ISLET_FRAME_LOG").and_then(|path| {
        std::fs::File::create(path)
            .ok()
            .map(|file| (std::io::BufWriter::new(file), Instant::now(), 0u64))
    });

    let mut dirty = true;
    let mut suspended = false;
    let mut generation = 0;
    let mut reported_settled = None;
    loop {
        let mut stop = false;
        while let Ok(command) = rx.try_recv() {
            if apply_command(
                &mut renderer,
                command,
                &mut dirty,
                &mut suspended,
                &mut generation,
            ) {
                stop = true;
                break;
            }
        }
        if stop {
            break;
        }

        if suspended {
            if let Some((_, last, _)) = &mut frame_log {
                *last = Instant::now();
            }
            match rx.recv() {
                Ok(command) => {
                    if apply_command(
                        &mut renderer,
                        command,
                        &mut dirty,
                        &mut suspended,
                        &mut generation,
                    ) {
                        break;
                    }
                }
                Err(_) => break,
            }
            continue;
        }

        let now = clock_now();
        if dirty || renderer.needs_frame(now) {
            let morphing = renderer.is_morphing(now);
            if !dirty {
                // Every visible animation follows the compositor's actual
                // refresh cadence, including bars and the interpolated seekbar.
                // The renderer still parks completely when nothing animates.
                wait_for_compositor_clock();
            }
            let last_frame = clock_now();
            let presented = match renderer.render(last_frame, dirty) {
                Ok(presented) => presented,
                Err(error) => {
                    tracing::error!(%error, "island render failed");
                    break;
                }
            };
            if renderer.take_departure_completed(last_frame) {
                unsafe {
                    let _ = PostMessageW(Some(notify), PREVIEW_DEPARTED, WPARAM(0), LPARAM(0));
                }
            }
            if reported_settled != Some(generation) && !renderer.is_morphing(clock_now()) {
                reported_settled = Some(generation);
                report_settled(generation);
            }
            if let Some((writer, last, count)) = frame_log.as_mut().filter(|_| presented) {
                use std::io::Write;
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(*last).as_secs_f64() * 1000.0;
                if *count > 0 {
                    let kind = if morphing { 'm' } else { 'c' };
                    let _ = writeln!(writer, "{elapsed:.3},{kind}");
                }
                *last = now;
                *count += 1;
                if *count % 120 == 0 {
                    let _ = writer.flush();
                }
            }
            dirty = false;
        } else {
            if reported_settled != Some(generation) {
                reported_settled = Some(generation);
                report_settled(generation);
            }
            if let Some((writer, _, _)) = &mut frame_log {
                use std::io::Write;
                let _ = writer.flush();
            }
            if let Some((_, last, count)) = &mut frame_log {
                *last = Instant::now();
                *count = 0;
            }
            // Parked. The timed wakeups are the one that releases graphics
            // after the island has been hidden for a while, and the resting
            // eyes' next blink.
            let parked_at = clock_now();
            let release = renderer.graphics_release_in(parked_at);
            let wake = release.or_else(|| renderer.wake_in(parked_at));
            let received = match wake {
                Some(delay) => match rx.recv_timeout(std::time::Duration::from_secs_f64(delay)) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => {
                        if release.is_some() {
                            renderer.release_graphics();
                            tracing::debug!("released island graphics after idle");
                        }
                        None
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(command) => Some(command),
                    Err(_) => break,
                },
            };
            if let Some(command) = received {
                if apply_command(
                    &mut renderer,
                    command,
                    &mut dirty,
                    &mut suspended,
                    &mut generation,
                ) {
                    break;
                }
            }
        }
    }

    if let Some((mut writer, _, _)) = frame_log {
        use std::io::Write;
        let _ = writer.flush();
    }

    if let Ok(mut hit) = hit.lock() {
        *hit = HitRegion::default();
    }
}

fn apply_command(
    renderer: &mut Renderer,
    command: RenderCommand,
    dirty: &mut bool,
    suspended: &mut bool,
    generation: &mut usize,
) -> bool {
    match command {
        RenderCommand::Pull(x, y, held) => {
            renderer.set_pull(x, y, held, clock_now());
            *dirty = true;
            false
        }
        RenderCommand::Depart => {
            renderer.depart_surface(clock_now(), surface_animations_enabled());
            *dirty = true;
            false
        }
        RenderCommand::Arrive => {
            renderer.arrive_surface(clock_now(), surface_animations_enabled());
            *dirty = true;
            false
        }
        RenderCommand::MediaHover(hover) => {
            renderer.set_media_hover(hover);
            *dirty = true;
            false
        }
        RenderCommand::WidgetHover(hover) => {
            renderer.set_widget_hover(hover);
            *dirty = true;
            false
        }
        RenderCommand::Snapshot {
            target,
            content,
            anchor_top,
            generation: snapshot_generation,
        } => {
            *generation = snapshot_generation;
            let now = clock_now();
            renderer.set_anchor(anchor_top, now);
            *dirty |= renderer.set_snapshot(target, *content, now);
            false
        }
        RenderCommand::Resize {
            width,
            height,
            dpi,
            logical_width,
            logical_height,
        } => {
            if let Err(error) = renderer.resize(width, height, dpi) {
                tracing::error!(%error, "island renderer resize failed");
            }
            renderer.set_logical_size(logical_width, logical_height);
            *dirty = true;
            false
        }
        RenderCommand::Suspend(value) => {
            *suspended = value;
            if !value {
                *dirty = true;
            }
            false
        }
        RenderCommand::Glass(glass) => {
            renderer.set_glass(glass);
            *dirty = true;
            false
        }
        RenderCommand::Stop => true,
    }
}

/// The see-through look. Its frost is Windows' blur, which Windows only
/// provides while its transparency effects are on (Settings >
/// Personalization > Colors); without it the glass is clear.
fn wants_glass(config: &Config) -> Option<islet_render::Glass> {
    (config.general.look == islet_core::config::IslandLook::Glass).then(|| islet_render::Glass {
        tint: config.general.glass_tint.clamp(0.0, 1.0),
        frost: windows_transparency_on(),
    })
}

fn windows_transparency_on() -> bool {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut value = 1u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: reads one DWORD into a local of that size.
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    read.is_err() || value != 0
}

type WaitForCompositorClock = unsafe extern "system" fn(u32, *const HANDLE, u32) -> u32;

/// Blocks until the next compositor frame. Windows 11 exposes the compositor
/// clock directly; Windows 10 falls back to `DwmFlush`. The Windows 11 export
/// is resolved at runtime so the binary still loads on Windows 10.
fn wait_for_compositor_clock() {
    static WAIT: OnceLock<Option<WaitForCompositorClock>> = OnceLock::new();
    let wait = WAIT.get_or_init(|| unsafe {
        let module = LoadLibraryW(w!("dcomp.dll")).ok()?;
        let proc = GetProcAddress(module, s!("DCompositionWaitForCompositorClock"))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            WaitForCompositorClock,
        >(proc))
    });
    unsafe {
        match wait {
            // A bounded timeout keeps the loop alive if the clock stalls
            // (display off, remote session).
            Some(wait) => {
                wait(0, std::ptr::null(), 100);
            }
            None => {
                let _ = DwmFlush();
            }
        }
    }
}

fn clock_now() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// The island clock in milliseconds, for [`BarLevels`] freshness.
fn clock_now_ms() -> u64 {
    (clock_now() * 1000.0) as u64
}

fn music_filter(config: &Config) -> MusicFilter {
    MusicFilter::new(config.media.music_only, &config.media.music_sites)
}

/// A paused player keeps its place beside another for the same delay a
/// lone paused player stays on the island.
fn media_pause_hold(config: &Config) -> std::time::Duration {
    std::time::Duration::from_secs(u64::from(config.media.pause_hide_seconds.max(1)))
}

/// The stats sampler runs for the stats widget or the stats glance.
fn needs_sampler(config: &Config) -> bool {
    config.widgets.system_stats
        || (config.general.always_on && config.general.glance == IdleGlance::Stats)
}

fn read_config(shared: &Arc<RwLock<Config>>) -> Config {
    shared
        .read()
        .map(|config| config.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
}

fn calculator_shortcut_held() -> bool {
    [VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(|key| unsafe { GetKeyState(i32::from(key.0)) < 0 })
}

fn point_from_lparam(lparam: LPARAM) -> POINT {
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    POINT { x, y }
}

/// `side`: -1 puts the window against the work area's left end, 1 its
/// right end, 0 centres it (see `IslandState::side`).
fn compute_window_layout(config: &Config, side: f32) -> WinResult<WindowLayout> {
    let monitor = if config.general.monitor == MonitorChoice::FollowCursor {
        let mut point = POINT::default();
        unsafe { GetCursorPos(&mut point) }?;
        unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) }
    } else {
        unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
    };
    let info = monitor_info(monitor).ok_or_else(windows::core::Error::from_thread)?;

    let mut dpi_x = 96;
    let mut dpi_y = 96;
    let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    let dpi = dpi_x.max(96);

    let width = (WINDOW_LOGICAL_WIDTH * dpi as f32 / 96.0).round() as i32;
    let work = info.rcWork;
    // At either edge the window covers the full work area, so the island
    // glides between the top and bottom edges inside one window (Dynamic
    // docking, dictation, and pulling it to the other edge) instead of a
    // window being moved and resized under it. Clicks pass through everything
    // outside the pill's own shape, so the tall window blocks nothing.
    let height = (work.bottom - work.top).max(1);
    let (height, y, logical_height) = (height, work.top, height as f32 * 96.0 / dpi as f32);
    let x = if side < 0.0 {
        work.left
    } else if side > 0.0 {
        work.right - width
    } else {
        work.left + ((work.right - work.left) - width) / 2
    };

    Ok(WindowLayout {
        x,
        y,
        width: width.max(1),
        height: height.max(1),
        dpi,
        anchor_top: config.general.position.home_is_top(),
        logical_height,
    })
}

fn apply_window_layout(hwnd: HWND, layout: WindowLayout) -> WinResult<()> {
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            layout.x,
            layout.y,
            layout.width,
            layout.height,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )
    }
}

fn scale_rect(rect: Rect, scale: f32) -> Rect {
    Rect::new(
        rect.x * scale,
        rect.y * scale,
        rect.width * scale,
        rect.height * scale,
    )
}

/// Builds a GDI region. GDI regions are aliased: wherever one cuts through
/// drawn pixels it leaves a staircase. Rounded shapes are therefore grown by
/// `margin` (the corner radius with them, keeping the offset even all round)
/// so the cut falls on transparent pixels; the squircle lies inside a
/// circular corner of the same radius.
unsafe fn build_region(region: WindowRegion) -> HRGN {
    let rounded = |rect: Rect, corner: f32, margin: f32| {
        let grow = (margin.ceil() as i32).max(1);
        let diameter = (corner * 2.0).round() as i32 + 2 * grow;
        CreateRoundRectRgn(
            rect.x.floor() as i32 - grow,
            rect.y.floor() as i32 - grow,
            rect.right().ceil() as i32 + grow + 1,
            rect.bottom().ceil() as i32 + grow + 1,
            diameter,
            diameter,
        )
    };
    match region {
        WindowRegion::Empty => CreateRectRgn(0, 0, 0, 0),
        WindowRegion::Box(rect) => CreateRectRgn(
            rect.x.floor() as i32,
            rect.y.floor() as i32,
            rect.right().ceil() as i32,
            rect.bottom().ceil() as i32,
        ),
        WindowRegion::Exact {
            main,
            main_corner,
            bubble,
            margin,
        } => {
            let combined = rounded(main, main_corner, margin);
            if let Some((bubble, corner)) = bubble {
                let extra = rounded(bubble, corner, margin);
                CombineRgn(Some(combined), Some(combined), Some(extra), RGN_OR);
                let _ = DeleteObject(extra.into());
            }
            combined
        }
    }
}

fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..MONITORINFO::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info)
}

fn demo_media() -> MediaCard {
    let art = demo_art();
    let accent = art
        .as_ref()
        .and_then(|art| islet_core::media::dominant_color(&art.pixels, art.width, art.height));
    MediaCard {
        title: "Midnight City".to_owned(),
        artist: "M83".to_owned(),
        source: "Spotify".to_owned(),
        playing: true,
        timeline: Some(Timeline {
            position: 91.5,
            duration: 243.0,
            sampled_at: clock_now(),
            rate: 1.0,
        }),
        art,
        accent,
        scrub: None,
        volume: Some(0.66),
        device: None,
        source_icon: None,
        lyrics: false,
        spotify: Default::default(),
        skips: Default::default(),
    }
}

/// Debug: `ISLET_DEMO_ART=<file>` gives the demo song a cover (raw
/// premultiplied BGRA, square), for Store screenshots.
fn demo_art() -> Option<islet_core::media::ArtImage> {
    let pixels = std::fs::read(std::env::var_os("ISLET_DEMO_ART")?).ok()?;
    let side = ((pixels.len() / 4) as f64).sqrt() as u32;
    (side > 0 && (side * side * 4) as usize == pixels.len()).then(|| islet_core::media::ArtImage {
        id: 0xDE70_0000_0000_0001,
        width: side,
        height: side,
        pixels: pixels.into(),
    })
}

fn demo_browser_media() -> MediaCard {
    MediaCard {
        title: "Lo-fi beats to study to".to_owned(),
        artist: "Lofi Girl".to_owned(),
        source: "Chrome".to_owned(),
        timeline: Some(Timeline {
            position: 600.0,
            duration: 1_800.0,
            sampled_at: clock_now(),
            rate: 1.0,
        }),
        accent: Some([236, 120, 140]),
        ..demo_media()
    }
}

fn demo_agent() -> AgentCard {
    AgentCard {
        project: "islet".to_owned(),
        activity: "Running cargo test".to_owned(),
        state: AgentState::Running,
    }
}

fn demo_needs_input() -> NotificationCard {
    NotificationCard {
        source: "Claude Code".to_owned(),
        title: "Permission needed".to_owned(),
        body: "Allow cargo clippy to run?".to_owned(),
        level: AlertLevel::NeedsInput,
        icon: None,
        action: None,
        progress: None,
        device: None,
    }
}

fn demo_done() -> NotificationCard {
    NotificationCard {
        source: "Claude Code".to_owned(),
        title: "Claude finished".to_owned(),
        body: "Refactored auth.rs and updated tests".to_owned(),
        level: AlertLevel::Success,
        icon: None,
        action: None,
        progress: None,
        device: None,
    }
}

/// How many looks `--demo` cycles through.
pub const DEMO_STATES: usize = 17;

fn demo_dictation() -> DictationCard {
    demo_dictation_as(DictationPhase::Recording, false)
}

fn demo_dictation_as(phase: DictationPhase, hands_free: bool) -> DictationCard {
    // A plausible speech waveform: syllable bursts with small pauses.
    let mut bars = [0u8; islet_core::island::DICTATION_BARS];
    for (index, bar) in bars.iter_mut().enumerate() {
        let burst =
            ((index as f32 * 0.9).sin() * 0.5 + 0.5) * ((index as f32 * 0.37).cos() * 0.4 + 0.6);
        *bar = (burst * 230.0) as u8;
    }
    DictationCard {
        elapsed_ms: 7_400,
        level: 0.72,
        phase,
        bars,
        hands_free,
        command: false,
    }
}

/// Settings asks the island to connect Spotify (`wparam` 1) or
/// disconnect it (0).
fn gmail_message() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // SAFETY: registers a message name.
    *MESSAGE.get_or_init(|| unsafe { windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(w!("Onyx.Gmail")) })
}

fn spotify_message() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // SAFETY: registers a message name.
    *MESSAGE.get_or_init(|| unsafe { windows::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(w!("Onyx.Spotify")) })
}

fn open_media_source(app_id: &str, source: &str) {
    if app_id.is_empty() && source.is_empty() {
        return;
    }

    if try_activate_window(app_id, source) {
        return;
    }

    let lower_app = app_id.to_ascii_lowercase();
    let lower_source = source.to_ascii_lowercase();

    if (lower_app.contains("spotify") || lower_source.contains("spotify"))
        && shell_execute("spotify:")
    {
        return;
    }

    if app_id.contains('!') {
        let uri = format!("shell:AppsFolder\\{app_id}");
        if shell_execute(&uri) {
            return;
        }
    }

    if (app_id.ends_with(".exe") || app_id.contains('\\') || app_id.contains('/'))
        && shell_execute(app_id)
    {
        return;
    }

    if !app_id.is_empty() {
        let uri = format!("shell:AppsFolder\\{app_id}");
        if shell_execute(&uri) {
            return;
        }
        let _ = shell_execute(app_id);
    }
}

/// Whether a media session belongs to a web browser.
fn is_browser(app_id: &str, source: &str) -> bool {
    // A music tab found inside a browser carries "browser#tab" as its id.
    if app_id.contains('#') {
        return true;
    }
    let name = format!("{app_id} {source}").to_ascii_lowercase();
    ["chrome", "msedge", "edge", "firefox", "brave", "opera", "vivaldi", "arc"]
        .iter()
        .any(|browser| name.contains(browser))
}

/// Percent-encodes text for a URL query.
fn url_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            b' ' => "+".to_owned(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn shell_execute(target: &str) -> bool {
    let wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    result.0 as usize > 32
}

struct WindowFinder {
    needles: Vec<String>,
    found: Option<HWND>,
}

fn try_activate_window(app_id: &str, source: &str) -> bool {
    let Some(hwnd) = find_app_window(app_id, source) else {
        return false;
    };
    activate_window(hwnd)
}

/// The top-level window of the app behind a media session, if it is open.
fn find_app_window(app_id: &str, source: &str) -> Option<HWND> {
    let mut needles = Vec::new();
    let lower_source = source.to_ascii_lowercase();
    let lower_app = app_id.to_ascii_lowercase();

    if !lower_source.is_empty() {
        needles.push(lower_source.clone());
    }

    let base = lower_app.rsplit(['\\', '/']).next().unwrap_or(&lower_app);
    let base = base.split('!').next().unwrap_or(base);
    let base = base.split('_').next().unwrap_or(base);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    if !base.is_empty() && !needles.iter().any(|n| n == base) {
        needles.push(base.to_owned());
    }

    if (lower_app.contains("spotify") || lower_source.contains("spotify"))
        && !needles.iter().any(|n| n == "spotify")
    {
        needles.push("spotify".to_owned());
    }

    if needles.is_empty() {
        return None;
    }

    let mut finder = WindowFinder {
        needles,
        found: None,
    };

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let finder = &mut *(lparam.0 as *mut WindowFinder);
        if is_candidate_window(hwnd, &finder.needles) {
            finder.found = Some(hwnd);
            return false.into();
        }
        true.into()
    }

    unsafe {
        let _ = EnumWindows(
            Some(enum_proc),
            LPARAM(std::ptr::addr_of_mut!(finder) as isize),
        );
    }
    finder.found
}

fn activate_window(hwnd: HWND) -> bool {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        } else {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }

        let foreground = GetForegroundWindow();
        let foreground_thread = GetWindowThreadProcessId(foreground, None);
        let target_thread = GetWindowThreadProcessId(hwnd, None);
        let current_thread = GetCurrentThreadId();

        if foreground_thread != 0 && foreground_thread != target_thread {
            let _ = AttachThreadInput(current_thread, foreground_thread, true);
            let _ = AttachThreadInput(current_thread, target_thread, true);
            let _ = SetForegroundWindow(hwnd);
            let _ = BringWindowToTop(hwnd);
            let _ = AttachThreadInput(current_thread, target_thread, false);
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        } else {
            let _ = SetForegroundWindow(hwnd);
        }
    }
    true
}

/// A window of some other app, not the desktop, the taskbar or Onyx's own
/// settings (whose full-screen customize view shows the island on purpose).
/// Window classes of Windows' own screens and overlays: the desktop, the
/// taskbar, Alt+Tab and Task View. They can cover the whole screen without
/// a frame, but are not a full-screen app.
const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "XamlExplorerHostIslandWindow",
    "MultitaskingViewFrame",
    "TaskSwitcherWnd",
    "ForegroundStaging",
    "Windows.UI.Core.CoreWindow",
];

/// Programs that draw Windows' own overlays: Start, search, notifications
/// and quick settings, the touch keyboard and emoji panel, the lock screen
/// and the screenshot overlay. And Onyx's own settings.
const SHELL_PROGRAMS: &[&str] = &[
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
    "shellexperiencehost.exe",
    "shellhost.exe",
    "textinputhost.exe",
    "lockapp.exe",
    "screenclippinghost.exe",
    "islet-settings.exe",
];

/// The class and program file name ("firefox.exe") of a window.
fn window_owner(hwnd: HWND) -> (String, String) {
    let mut class = [0u16; 128];
    let length = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    let class = String::from_utf16_lossy(&class[..length]);
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return (class, String::new());
    };
    let mut path = [0u16; 1024];
    let mut size = path.len() as u32;
    let named = unsafe {
        QueryFullProcessImageNameW(process, PROCESS_NAME_FORMAT(0), windows::core::PWSTR(path.as_mut_ptr()), &mut size)
    }
    .is_ok();
    unsafe {
        let _ = CloseHandle(process);
    }
    let exe = if named {
        let path = String::from_utf16_lossy(&path[..size as usize]);
        path.rsplit(['\\', '/']).next().unwrap_or_default().to_ascii_lowercase()
    } else {
        String::new()
    };
    (class, exe)
}

/// A window of some app, not Windows' own screens or Onyx.
fn is_app_window(hwnd: HWND) -> bool {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    let (class, exe) = window_owner(hwnd);
    !SHELL_CLASSES.contains(&class.as_str()) && !SHELL_PROGRAMS.contains(&exe.as_str())
}

unsafe fn is_candidate_window(hwnd: HWND, needles: &[String]) -> bool {
    if !IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
        return false;
    }

    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 || pid == std::process::id() {
        return false;
    }

    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if ex_style & WS_EX_TOOLWINDOW.0 != 0 {
        return false;
    }

    // 1. Process image name.
    if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
        let mut path_buf = [0u16; 1024];
        let mut size = path_buf.len() as u32;
        let success = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(path_buf.as_mut_ptr()),
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(process);

        if success && size > 0 {
            let path = String::from_utf16_lossy(&path_buf[..size as usize]).to_ascii_lowercase();
            let file_name = path.rsplit(['\\', '/']).next().unwrap_or(&path);
            for needle in needles {
                if file_name.contains(needle) {
                    return true;
                }
            }
        }
    }

    // 2. Window title.
    let title_len = GetWindowTextLengthW(hwnd);
    if title_len > 0 {
        let mut title_buf = vec![0u16; (title_len + 1) as usize];
        let copied = GetWindowTextW(hwnd, &mut title_buf);
        if copied > 0 {
            let title =
                String::from_utf16_lossy(&title_buf[..copied as usize]).to_ascii_lowercase();
            for needle in needles {
                if title.contains(needle) {
                    return true;
                }
            }
        }
    }

    false
}

fn surface_animations_enabled() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    let mut enabled = windows::core::BOOL(1);
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut windows::core::BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    enabled.as_bool()
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn browsers_are_recognised_and_queries_are_encoded() {
        assert!(is_browser("Chrome", ""));
        assert!(is_browser("MSEdge", "Microsoft Edge"));
        assert!(!is_browser("Spotify.exe", "Spotify"));
        assert_eq!(url_encode("Hey Jude & co"), "Hey+Jude+%26+co");
    }
}

/// The clipboard's text, for pasting a task.
fn clipboard_text() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    // SAFETY: the clipboard is opened and closed here; the locked memory
    // is read up to its terminator and unlocked before closing.
    unsafe {
        OpenClipboard(None).ok()?;
        let text = GetClipboardData(CF_UNICODETEXT).ok().and_then(|handle| {
            let memory = HGLOBAL(handle.0);
            let pointer = GlobalLock(memory) as *const u16;
            if pointer.is_null() {
                return None;
            }
            let mut length = 0;
            while *pointer.add(length) != 0 && length < 4096 {
                length += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(pointer, length));
            let _ = GlobalUnlock(memory);
            Some(text)
        });
        let _ = CloseClipboard();
        text
    }
}
