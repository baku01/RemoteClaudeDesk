//! Seeing and using the host's screen, when its user allowed it for the session.
//!
//! Text first, pictures when needed, which is what keeps it affordable (an image is ~1,300
//! tokens, a window's elements usually a few hundred):
//! - `screen_state` lists the open windows and the numbered elements of one, from the
//!   accessibility tree (UI Automation on Windows, AX on macOS);
//! - `screen_act` runs several steps in one call and answers with only what changed. A click
//!   on an element number is done through accessibility (press, select, toggle, focus), with
//!   the mouse only when the element offers no such action; points of the last screenshot
//!   always use the mouse;
//! - `screenshot` is the fallback for what the tree does not show, shrunk to 1280×800, with a
//!   zoom into a region at full resolution for small text.
//!
//! Everything runs on one thread per session (`Screen`), which owns the platform state: COM on
//! Windows, the element numbers and the last screenshot's geometry.

mod capture;
mod input;
mod launch;
mod view;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use tokio::sync::oneshot;

use crate::protocol::{MouseButton, Op, ScreenAction};
use crate::tools::Outcome;
use capture::Mapping;
use view::{Registry, Target, WindowInfo};

/// Budgets for one tree walk (MacosUseSDK's: 2,000 elements, 5 s, 200 children per element).
const MAX_VISITED: usize = 2000;
const MAX_WALK_TIME: Duration = Duration::from_secs(4);
const MAX_CHILDREN: usize = 200;
/// Time for the interface to react before reading what changed.
const SETTLE: Duration = Duration::from_millis(600);
const MAX_WAIT_MS: u64 = 10_000;
const MAX_WINDOWS: usize = 15;
/// How long `open` waits for the program's window (a cold Excel takes several seconds).
const OPEN_WAIT: Duration = Duration::from_secs(15);

/// The session's screen thread. Cloning shares it; it stops when the last clone is dropped.
#[derive(Clone)]
pub struct Screen {
    jobs: mpsc::Sender<(Op, oneshot::Sender<Outcome>)>,
}

impl Screen {
    /// `allowed` is the host user's permission; once cleared, every op and every remaining
    /// step of a running `ScreenAct` is refused.
    pub fn start(allowed: Arc<AtomicBool>) -> Self {
        let (jobs, rx) = mpsc::channel::<(Op, oneshot::Sender<Outcome>)>();
        std::thread::Builder::new()
            .name("rcd-screen".into())
            .spawn(move || {
                #[cfg(windows)]
                platform::dpi_aware();
                let mut worker = Worker {
                    allowed,
                    ..Worker::default()
                };
                while let Ok((op, reply)) = rx.recv() {
                    let outcome = if worker.allowed() {
                        worker.handle(op).unwrap_or_else(|e| Outcome::err(format!("{e:#}")))
                    } else {
                        Outcome::err(STOPPED)
                    };
                    let _ = reply.send(outcome);
                }
            })
            .expect("spawning the screen thread");
        Self { jobs }
    }

    /// Runs a screen op (`ScreenState`, `Screenshot`, `ScreenAct`); one at a time, in order.
    pub async fn run(&self, op: Op) -> Outcome {
        let (reply, answer) = oneshot::channel();
        if self.jobs.send((op, reply)).is_err() {
            return Outcome::err("the screen thread stopped");
        }
        answer.await.unwrap_or_else(|_| Outcome::err("the screen thread stopped"))
    }
}

const STOPPED: &str = "the remote user took back the screen: screen control is off for the rest of this session";

#[derive(Default)]
struct Worker {
    allowed: Arc<AtomicBool>,
    #[cfg(any(windows, target_os = "macos"))]
    tree: Option<platform::Tree>,
    input: Option<input::Input>,
    registry: Registry,
    mapping: Option<Mapping>,
    /// Element steps of the current `act` that fell back to the mouse.
    mouse_fallbacks: usize,
    /// Lines the current `act` adds to its answer (what `open` found).
    notes: Vec<String>,
}

impl Worker {
    fn allowed(&self) -> bool {
        self.allowed.load(Ordering::SeqCst)
    }

    fn handle(&mut self, op: Op) -> Result<Outcome> {
        match op {
            Op::ScreenState { window, query } => self.state(window.as_deref(), query.as_deref()).map(Outcome::ok),
            Op::Screenshot { region: None } => {
                let focused = windows().ok().and_then(|w| view::pick_window(&w, None).map(|w| w.bounds.center()));
                let shot = capture::screenshot(focused)?;
                self.mapping = Some(shot.mapping);
                let mut outcome = Outcome::ok(shot.text);
                outcome.image = Some(shot.image);
                Ok(outcome)
            }
            Op::Screenshot { region: Some(region) } => {
                let last = self
                    .mapping
                    .ok_or_else(|| anyhow!("take a screenshot first; region refers to it"))?;
                let (image, text) = capture::zoom(&last, region)?;
                let mut outcome = Outcome::ok(text);
                outcome.image = Some(image);
                Ok(outcome)
            }
            Op::ScreenAct { actions } => self.act(actions),
            other => bail!("{} is not a screen operation", other.summary()),
        }
    }

    fn state(&mut self, wanted: Option<&str>, query: Option<&str>) -> Result<String> {
        let all = windows()?;
        let mut out = view::windows_text(&all);
        let window = view::pick_window(&all, wanted).ok_or_else(|| match wanted {
            Some(w) => anyhow!("no open window has \"{w}\" in its title\n\n{out}"),
            None => anyhow!("no window is open"),
        })?;
        out.push('\n');
        match self.read(window) {
            Ok(read) => out.push_str(&self.registry.listing(&read, query)),
            Err(e) => out.push_str(&format!(
                "Could not read the elements of {}: {e:#}. Use a screenshot.\n",
                window.label()
            )),
        }
        Ok(out)
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn tree(&mut self) -> Result<&mut platform::Tree> {
        if self.tree.is_none() {
            self.tree = Some(platform::Tree::new()?);
        }
        Ok(self.tree.as_mut().expect("just set"))
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn read(&mut self, window: &WindowInfo) -> Result<view::Read> {
        let (nodes, truncated) = self.tree()?.read(window)?;
        Ok(self.registry.read(window, nodes, truncated))
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn read(&mut self, _window: &WindowInfo) -> Result<view::Read> {
        bail!("reading windows is only implemented on Windows and macOS")
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn focus(&mut self, window: &WindowInfo) -> Result<()> {
        self.tree()?.focus(window)
    }

    /// A click on `target` through accessibility; `false` when it needs the mouse.
    #[cfg(any(windows, target_os = "macos"))]
    fn press(&mut self, target: Target) -> bool {
        self.tree().and_then(|t| t.press(target.index)).unwrap_or(false)
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn focus_element(&mut self, target: Target) -> bool {
        self.tree().and_then(|t| t.focus_element(target.index)).unwrap_or(false)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn press(&mut self, _target: Target) -> bool {
        false
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn focus_element(&mut self, _target: Target) -> bool {
        false
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn focus(&mut self, _window: &WindowInfo) -> Result<()> {
        bail!("focusing windows is only implemented on Windows and macOS")
    }

    fn input(&mut self) -> Result<&mut input::Input> {
        if self.input.is_none() {
            self.input = Some(input::Input::new()?);
        }
        Ok(self.input.as_mut().expect("just set"))
    }

    fn target(&self, number: u32) -> Result<Target> {
        self.registry
            .target(number)
            .ok_or_else(|| anyhow!("element [{number}] is not in the latest screen_state; read the window again"))
    }

    /// An element number of the latest read, or a point of the last screenshot.
    fn point(&self, element: Option<u32>, x: Option<i32>, y: Option<i32>) -> Result<(i32, i32)> {
        match (element, x, y) {
            (Some(n), _, _) => self.target(n).map(|t| t.point),
            (None, Some(x), Some(y)) => {
                let mapping = self
                    .mapping
                    .ok_or_else(|| anyhow!("x/y refer to a screenshot; take one first, or use an element number"))?;
                Ok(mapping.to_screen(x, y))
            }
            _ => bail!("give an element number, or both x and y"),
        }
    }

    fn act(&mut self, actions: Vec<ScreenAction>) -> Result<Outcome> {
        if actions.is_empty() {
            bail!("no actions given");
        }
        let total = actions.len();
        self.mouse_fallbacks = 0;
        self.notes.clear();
        let mut failure = None;
        for (i, action) in actions.into_iter().enumerate() {
            if !self.allowed() {
                failure = Some(format!("Stopped before step {} of {total}: {STOPPED}.\n", i + 1));
                break;
            }
            if let Err(e) = self.step(&action) {
                failure = Some(format!("Step {} of {total} ({}) failed: {e:#}\n", i + 1, action.summary()));
                break;
            }
        }
        std::thread::sleep(SETTLE);
        let mut out = failure.clone().unwrap_or_else(|| format!("Done ({total} steps).\n"));
        for note in self.notes.drain(..) {
            out.push_str(&note);
            out.push('\n');
        }
        if self.mouse_fallbacks > 0 {
            out.push_str(&format!(
                "{} element click(s) had no accessibility action and used the mouse at the element's center.\n",
                self.mouse_fallbacks
            ));
        }
        match windows().map(|all| view::pick_window(&all, None).cloned()) {
            Ok(Some(window)) => match self.read(&window) {
                Ok(read) => out.push_str(&self.registry.changes(&read)),
                Err(e) => out.push_str(&format!("Could not read {}: {e:#}. Check with a screenshot.\n", window.label())),
            },
            Ok(None) => out.push_str("No window is open now.\n"),
            Err(e) => out.push_str(&format!("Could not list the windows: {e:#}\n")),
        }
        Ok(Outcome {
            ok: failure.is_none(),
            output: out,
            image: None,
        })
    }

    fn step(&mut self, action: &ScreenAction) -> Result<()> {
        match action {
            ScreenAction::Click {
                element,
                x,
                y,
                button,
                clicks,
            } => {
                // A plain click on an element: through accessibility when it can. Right and
                // double clicks have no accessibility equivalent and always use the mouse.
                if let (Some(n), MouseButton::Left, 1) = (element, button, clicks) {
                    let target = self.target(*n)?;
                    if self.press(target) {
                        return Ok(());
                    }
                    self.mouse_fallbacks += 1;
                    return self.input()?.click(target.point, MouseButton::Left, 1);
                }
                let at = self.point(*element, *x, *y)?;
                self.input()?.click(at, *button, *clicks)
            }
            ScreenAction::Type { text, element } => {
                if let Some(n) = element {
                    let target = self.target(*n)?;
                    if !self.focus_element(target) {
                        self.mouse_fallbacks += 1;
                        self.input()?.click(target.point, MouseButton::Left, 1)?;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                self.input()?.type_text(text)
            }
            ScreenAction::Key { keys } => self.input()?.keys(keys),
            ScreenAction::Move { element, x, y } => {
                let at = self.point(*element, *x, *y)?;
                self.input()?.move_to(at)
            }
            ScreenAction::Open { target } => self.open(target),
            ScreenAction::Scroll {
                direction,
                amount,
                element,
                x,
                y,
            } => {
                let at = if element.is_some() || (x.is_some() && y.is_some()) {
                    Some(self.point(*element, *x, *y)?)
                } else {
                    None
                };
                self.input()?.scroll(at, *direction, *amount)
            }
            ScreenAction::Drag { from, to } => {
                let from = self.point(None, Some(from[0]), Some(from[1]))?;
                let to = self.point(None, Some(to[0]), Some(to[1]))?;
                self.input()?.drag(from, to)
            }
            ScreenAction::Focus { window } => {
                let all = windows()?;
                let target = view::pick_window(&all, Some(window))
                    .cloned()
                    .ok_or_else(|| anyhow!("no open window has \"{window}\" in its title"))?;
                self.focus(&target)
            }
            ScreenAction::Wait { ms } => {
                std::thread::sleep(Duration::from_millis((*ms).min(MAX_WAIT_MS)));
                Ok(())
            }
        }
    }
}

impl Worker {
    /// Starts the program and waits until its window is in front: a new window, or (for a
    /// program that was already running) a change of the front window.
    fn open(&mut self, target: &str) -> Result<()> {
        let before = windows().unwrap_or_default();
        let front_before = before.iter().find(|w| w.focused).map(|w| w.id);
        let found = launch::open(target)?;
        let started = std::time::Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(300));
            if !self.allowed() {
                bail!(STOPPED);
            }
            let now = windows().unwrap_or_default();
            if let Some(new) = now.iter().find(|w| !before.iter().any(|b| b.id == w.id)) {
                if !new.focused {
                    let _ = self.focus(new);
                }
                self.notes.push(format!("Opened {found}: {} is in front.", new.label()));
                return Ok(());
            }
            if let Some(front) = now.iter().find(|w| w.focused) {
                if Some(front.id) != front_before {
                    self.notes.push(format!("Opened {found}: {} is in front.", front.label()));
                    return Ok(());
                }
            }
            if started.elapsed() > OPEN_WAIT {
                self.notes.push(format!(
                    "Started {found}, but no new window showed up in {} s; it may still be \
                     loading or have opened in the background. Check with screen_state.",
                    OPEN_WAIT.as_secs()
                ));
                return Ok(());
            }
        }
    }
}

/// Visible top-level windows, focused first.
fn windows() -> Result<Vec<WindowInfo>> {
    let mut list: Vec<WindowInfo> = platform_windows()?
        .into_iter()
        // Untitled slivers are tooltips, shadows and menu-bar extras.
        .filter(|w| !(w.title.is_empty() && w.app.is_empty()) && w.bounds.w > 40 && w.bounds.h > 40)
        .collect();
    list.sort_by_key(|w| (!w.focused, w.minimized));
    list.truncate(MAX_WINDOWS);
    Ok(list)
}

#[cfg(target_os = "macos")]
fn platform_windows() -> Result<Vec<WindowInfo>> {
    macos::windows()
}

/// `xcap` leaves out this app's own windows, so Claude never clicks its controls.
#[cfg(not(target_os = "macos"))]
fn platform_windows() -> Result<Vec<WindowInfo>> {
    let all = xcap::Window::all().map_err(|e| anyhow!("listing the windows: {e}"))?;
    Ok(all
        .into_iter()
        .filter_map(|w| {
            Some(WindowInfo {
                id: w.id().ok()?,
                pid: w.pid().ok()?,
                title: w.title().unwrap_or_default(),
                app: w.app_name().unwrap_or_default(),
                bounds: view::Rect::new(w.x().ok()?, w.y().ok()?, w.width().ok()? as i32, w.height().ok()? as i32),
                focused: w.is_focused().unwrap_or(false),
                minimized: w.is_minimized().unwrap_or(false),
            })
        })
        .collect())
}
