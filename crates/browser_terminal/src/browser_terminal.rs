//! A tab that runs `terminal-browser` in a PTY and draws its kitty graphics images.
//!
//! terminal-browser draws the whole page as kitty graphics images, so this view draws
//! only the image placements and no text cells.
#![cfg(target_os = "macos")]

mod browser_program;
#[cfg(test)]
mod browser_terminal_tests;
mod terminal_input;

use std::{
    cell::RefCell,
    io::{Read as _, Write},
    path::Path,
    rc::Rc,
    sync::Arc,
};

use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use futures::{StreamExt as _, channel::mpsc};
use gpui::{
    Action, App, AppContext as _, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, RenderImage, ScrollEvent, SharedString, Size, Task, Window, canvas, div, point,
    px, size,
};
use image::{Frame, RgbaImage};
use libghostty_vt::{
    Terminal, TerminalOptions,
    fmt::{Format, Formatter, FormatterOptions},
    kitty::graphics::{ImageFormat, PlacementIterator},
};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use schemars::JsonSchema;
use serde::Deserialize;
use smallvec::SmallVec;
use ui::prelude::*;
use util::ResultExt as _;
use workspace::{
    Toast, Workspace,
    item::{Item, ItemEvent},
    notifications::NotificationId,
};

use browser_program::{MANAGED_VERSION, PROGRAM, install_managed_program, installed_program};
use terminal_input::{MouseInput, encode_key, encode_mouse, scroll_events};

/// Opens terminal-browser in a tab.
#[derive(Clone, Default, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = browser_terminal)]
#[serde(deny_unknown_fields)]
pub struct Open {
    /// The page to open. When absent, terminal-browser opens its start page.
    #[serde(default)]
    pub url: Option<String>,
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, action: &Open, window, cx| {
            match installed_program() {
                Some(program) => {
                    open_browser_terminal(workspace, &program, action.url.as_deref(), window, cx)
                }
                None => download_and_open(workspace, action.url.clone(), window, cx),
            }
        });
    })
    .detach();
}

struct BrowserProgramDownload;

fn download_and_open(
    workspace: &mut Workspace,
    url: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let toast_id = NotificationId::unique::<BrowserProgramDownload>();
    workspace.show_toast(
        Toast::new(
            toast_id.clone(),
            format!("Downloading {PROGRAM} {MANAGED_VERSION}…"),
        ),
        cx,
    );
    let install = install_managed_program(cx);
    cx.spawn_in(window, async move |workspace, cx| {
        let installed = install.await;
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.dismiss_toast(&toast_id, cx);
            match installed {
                Ok(program) => {
                    open_browser_terminal(workspace, &program, url.as_deref(), window, cx)
                }
                Err(error) => workspace.show_error(error, cx),
            }
        })
    })
    .detach_and_log_err(cx);
}

fn open_browser_terminal(
    workspace: &mut Workspace,
    program: &Path,
    url: Option<&str>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    match BrowserTerminal::new(program, url, cx) {
        Ok(browser_terminal) => {
            workspace.add_item_to_active_pane(Box::new(browser_terminal), None, true, window, cx)
        }
        Err(error) => workspace.show_error(error, cx),
    }
}

/// The size of one terminal cell, in logical pixels. terminal-browser fills the
/// grid with an image, so the cell size only sets the image resolution.
const CELL_WIDTH: Pixels = px(8.);
const CELL_HEIGHT: Pixels = px(16.);

/// terminal-browser asks these terminals to split panes through their own CLIs.
/// It must see a plain kitty-graphics terminal instead.
const TERMINAL_DETECTION_VARIABLES: &[&str] = &[
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "GHOSTTY_RESOURCES_DIR",
    "ITERM_SESSION_ID",
    "WEZTERM_PANE",
    "TMUX",
    "REX_BLOCK",
    "SUPACODE_SURFACE_ID",
    "TTY7_PANE",
    "VSCODE_INJECTION",
    "HERDR_PANE_ID",
];

/// The PTY closes a moment before the process exit status is ready.
const EXIT_STATUS_POLLS: usize = 20;
const EXIT_STATUS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

/// Each page frame is one full RGBA image, so the limit holds a few frames of a large pane.
const KITTY_IMAGE_STORAGE_LIMIT: u64 = 256 * 1024 * 1024;

type PtyInput = Rc<RefCell<Box<dyn Write + Send>>>;

pub struct BrowserTerminal {
    title: SharedString,
    terminal: Terminal<'static, 'static>,
    pty: Box<dyn MasterPty + Send>,
    pty_input: PtyInput,
    child: Box<dyn Child + Send + Sync>,
    grid: Grid,
    origin: Point<Pixels>,
    pending_scroll_lines: f32,
    shown_generation: u64,
    images: HashMap<u32, ShownImage>,
    placements: Vec<ShownPlacement>,
    exit_message: Option<SharedString>,
    focus_handle: FocusHandle,
    _pty_output: Task<()>,
}

impl BrowserTerminal {
    fn new(program: &Path, url: Option<&str>, cx: &mut App) -> Result<Entity<Self>> {
        let grid = Grid::fit(size(px(800.), px(480.)), 1.);
        let pty_pair = native_pty_system()
            .openpty(grid.pty_size())
            .context("open browser terminal pty")?;
        let child = pty_pair
            .slave
            .spawn_command(browser_command(program, url))
            .with_context(|| format!("start {}", program.display()))?;
        let mut pty_output = pty_pair
            .master
            .try_clone_reader()
            .context("read browser terminal pty")?;
        let pty_input: PtyInput = Rc::new(RefCell::new(
            pty_pair
                .master
                .take_writer()
                .context("write browser terminal pty")?,
        ));
        let terminal = new_terminal(grid, pty_input.clone())?;

        let (output_sender, mut output_receiver) = mpsc::unbounded::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buffer = vec![0; 1 << 20];
            loop {
                match pty_output.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if output_sender.unbounded_send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let title = url.unwrap_or(PROGRAM).to_string().into();
        Ok(cx.new(|cx| {
            let pty_output = cx.spawn(async move |this, cx| {
                while let Some(mut output) = output_receiver.next().await {
                    while let Ok(more) = output_receiver.try_recv() {
                        output.extend_from_slice(&more);
                    }
                    let shown = this.update(cx, |this: &mut Self, cx: &mut Context<Self>| {
                        this.show_output(&output, cx)
                    });
                    match shown {
                        Ok(result) => result.log_err(),
                        Err(_) => return,
                    };
                }
                for _ in 0..EXIT_STATUS_POLLS {
                    let finished = this.update(cx, |this: &mut Self, cx: &mut Context<Self>| {
                        this.finish_if_exited(cx)
                    });
                    if finished.unwrap_or(true) {
                        return;
                    }
                    cx.background_executor()
                        .timer(EXIT_STATUS_POLL_INTERVAL)
                        .await;
                }
            });
            Self {
                title,
                terminal,
                pty: pty_pair.master,
                pty_input,
                child,
                grid,
                origin: Point::default(),
                pending_scroll_lines: 0.,
                shown_generation: 0,
                images: HashMap::default(),
                placements: Vec::new(),
                exit_message: None,
                focus_handle: cx.focus_handle(),
                _pty_output: pty_output,
            }
        }))
    }

    fn show_output(&mut self, output: &[u8], cx: &mut Context<Self>) -> Result<()> {
        self.terminal.vt_write(output);
        let generation = self
            .terminal
            .kitty_graphics()
            .context("read kitty graphics")?
            .generation()
            .context("read kitty graphics generation")?;
        if generation == self.shown_generation {
            return Ok(());
        }
        self.shown_generation = generation;
        self.show_placements(cx)?;
        cx.notify();
        Ok(())
    }

    /// Closes the tab after a clean exit. After a failed exit, the tab stays open and shows why.
    fn finish_if_exited(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(status) = self.child.try_wait().ok().flatten() else {
            return false;
        };
        let screen = screen_text(&self.terminal).log_err().unwrap_or_default();
        if status.success() {
            log::info!("{PROGRAM} exited with code 0. Last screen:\n{screen}");
            cx.emit(ItemEvent::CloseItem);
            return true;
        }
        let message = format!(
            "{PROGRAM} exited with code {}.\n\n{screen}",
            status.exit_code()
        );
        log::error!("{message}");
        self.exit_message = Some(message.into());
        cx.notify();
        true
    }

    fn show_placements(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let placements = visible_placements(&self.terminal)?;
        let mut images = HashMap::default();
        for placement in &placements {
            let cached = self
                .images
                .remove(&placement.image_id)
                .filter(|shown| shown.generation == placement.image_generation);
            let shown = match cached {
                Some(shown) => shown,
                None => ShownImage {
                    generation: placement.image_generation,
                    image: render_image(&self.terminal, placement.image_id)?,
                },
            };
            images.insert(placement.image_id, shown);
        }
        for (_, replaced) in self.images.drain() {
            cx.drop_image(replaced.image, None);
        }
        self.placements = placements
            .into_iter()
            .filter_map(|placement| {
                let image = images.get(&placement.image_id)?.image.clone();
                Some(ShownPlacement { placement, image })
            })
            .collect();
        self.images = images;
        Ok(())
    }

    fn fit_to(&mut self, bounds: Bounds<Pixels>, scale_factor: f32) -> Result<()> {
        self.origin = bounds.origin;
        let grid = Grid::fit(bounds.size, scale_factor);
        if grid == self.grid {
            return Ok(());
        }
        let (cell_width, cell_height) = grid.cell_pixels();
        self.terminal
            .resize(grid.columns, grid.rows, cell_width, cell_height)
            .context("resize browser terminal")?;
        self.pty
            .resize(grid.pty_size())
            .context("resize browser terminal pty")?;
        self.grid = grid;
        Ok(())
    }

    fn write_input(&self, input: &[u8]) -> Result<()> {
        self.pty_input
            .borrow_mut()
            .write_all(input)
            .context("send input to browser terminal")
    }

    fn send_mouse(&self, input: MouseInput) -> Result<()> {
        let encoded = encode_mouse(&self.terminal, self.grid, self.origin, input)?;
        self.write_input(&encoded)
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let action = if event.is_held {
            libghostty_vt::key::Action::Repeat
        } else {
            libghostty_vt::key::Action::Press
        };
        if self.send_key(&event.keystroke, action) {
            cx.stop_propagation();
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.send_key(&event.keystroke, libghostty_vt::key::Action::Release) {
            cx.stop_propagation();
        }
    }

    /// Returns whether the terminal took the key. Command-key shortcuts stay with miZed.
    fn send_key(&self, keystroke: &gpui::Keystroke, action: libghostty_vt::key::Action) -> bool {
        if keystroke.modifiers.platform {
            return false;
        }
        let encoded = encode_key(&self.terminal, keystroke, action);
        match encoded {
            Ok(Some(input)) => {
                self.write_input(&input).log_err();
                true
            }
            Ok(None) => false,
            Err(error) => {
                log::error!("{error:#}");
                false
            }
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        self.send_mouse(MouseInput::press(event)).log_err();
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.send_mouse(MouseInput::release(event)).log_err();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, _: &mut Context<Self>) {
        self.send_mouse(MouseInput::motion(event)).log_err();
    }

    fn scroll(&mut self, event: &ScrollEvent, _: &mut Window, _: &mut Context<Self>) {
        let lines = event.delta.pixel_delta(CELL_HEIGHT).y / CELL_HEIGHT;
        let (inputs, remainder) = scroll_events(self.pending_scroll_lines + lines, event);
        self.pending_scroll_lines = remainder;
        for input in inputs {
            self.send_mouse(input).log_err();
        }
    }
}

impl Drop for BrowserTerminal {
    fn drop(&mut self) {
        self.child
            .kill()
            .context("stop terminal-browser")
            .log_err();
    }
}

impl EventEmitter<ItemEvent> for BrowserTerminal {}

impl Focusable for BrowserTerminal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BrowserTerminal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(message) = &self.exit_message {
            return div()
                .track_focus(&self.focus_handle)
                .size_full()
                .p_4()
                .child(Label::new(message.clone()))
                .into_any_element();
        }
        let this = cx.weak_entity();
        let placements = self.placements.clone();
        div()
            .track_focus(&self.focus_handle)
            .key_context("BrowserTerminal")
            .size_full()
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_any_mouse_down(cx.listener(Self::mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_scroll(cx.listener(Self::scroll))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let scale_factor = window.scale_factor();
                        this.update(cx, |this, _| this.fit_to(bounds, scale_factor))
                            .log_err();
                    },
                    move |bounds, _, window, _| {
                        for shown in placements {
                            window
                                .paint_image(
                                    bounds,
                                    shown.placement.bounds(bounds.origin),
                                    Default::default(),
                                    shown.image,
                                    0,
                                    false,
                                )
                                .log_err();
                        }
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }
}

impl Item for BrowserTerminal {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.title.clone()
    }

    fn to_item_events(event: &ItemEvent, f: &mut dyn FnMut(ItemEvent)) {
        f(*event);
    }
}

fn browser_command(program: &Path, url: Option<&str>) -> CommandBuilder {
    let mut command = CommandBuilder::new(program);
    if let Some(url) = url {
        command.args(["open", url]);
    }
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env("TERMINAL_BROWSER_NO_TELEMETRY", "1");
    for variable in TERMINAL_DETECTION_VARIABLES {
        command.env_remove(variable);
    }
    if let Some(home) = std::env::var_os("HOME") {
        command.cwd(home);
    }
    command
}

fn new_terminal(grid: Grid, pty_input: PtyInput) -> Result<Terminal<'static, 'static>> {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: grid.columns,
        rows: grid.rows,
        max_scrollback: 0,
    })
    .context("create browser terminal")?;
    let (cell_width, cell_height) = grid.cell_pixels();
    terminal
        .resize(grid.columns, grid.rows, cell_width, cell_height)
        .context("size browser terminal")?;
    terminal
        .set_kitty_image_storage_limit(KITTY_IMAGE_STORAGE_LIMIT)
        .context("enable kitty images")?;
    terminal
        .set_kitty_image_from_shared_mem_allowed(true)
        .context("allow kitty images from shared memory")?;
    terminal
        .on_pty_write(move |_, reply| {
            pty_input
                .borrow_mut()
                .write_all(reply)
                .context("reply to terminal-browser")
                .log_err();
        })
        .context("route browser terminal replies")?;
    Ok(terminal)
}

fn screen_text(terminal: &Terminal<'static, 'static>) -> Result<String> {
    let options = FormatterOptions::new()
        .with_format(Format::Plain)
        .with_trim(true);
    let mut formatter = Formatter::new(terminal, options).context("read browser terminal text")?;
    let length = formatter
        .format_len()
        .context("measure browser terminal text")?;
    let mut text = vec![0; length];
    let written = formatter
        .format_buf(&mut text)
        .context("format browser terminal text")?;
    text.truncate(written);
    Ok(String::from_utf8_lossy(&text).into_owned())
}

fn visible_placements(terminal: &Terminal<'static, 'static>) -> Result<Vec<KittyPlacement>> {
    let graphics = terminal.kitty_graphics().context("read kitty graphics")?;
    let mut iterator = PlacementIterator::new().context("create kitty placement iterator")?;
    let mut iteration = iterator
        .update(&graphics)
        .context("iterate kitty placements")?;
    let mut placements = Vec::new();
    while let Some(placement) = iteration.next() {
        let image_id = placement.image_id().context("read kitty placement image")?;
        let Some(image) = graphics.image(image_id) else {
            continue;
        };
        let Some(position) = placement
            .viewport_pos(&image, terminal)
            .context("read kitty placement position")?
        else {
            continue;
        };
        let grid_size = placement
            .grid_size(&image, terminal)
            .context("read kitty placement size")?;
        placements.push(KittyPlacement {
            image_id,
            image_generation: image.generation().context("read kitty image generation")?,
            z: placement.z().context("read kitty placement layer")?,
            column: position.col,
            row: position.row,
            columns: grid_size.cols,
            rows: grid_size.rows,
        });
    }
    placements.sort_by_key(|placement| placement.z);
    Ok(placements)
}

fn render_image(terminal: &Terminal<'static, 'static>, image_id: u32) -> Result<Arc<RenderImage>> {
    let graphics = terminal.kitty_graphics().context("read kitty graphics")?;
    let image = graphics
        .image(image_id)
        .with_context(|| format!("show kitty image {image_id}: the image is gone"))?;
    let format = image.format().context("read kitty image format")?;
    ensure!(
        format == ImageFormat::Rgba,
        "show kitty image {image_id}: format {format:?} is not RGBA"
    );
    let mut pixels = image.data().context("read kitty image pixels")?.to_vec();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let width = image.width().context("read kitty image width")?;
    let height = image.height().context("read kitty image height")?;
    let buffer = RgbaImage::from_raw(width, height, pixels)
        .with_context(|| format!("show kitty image {image_id}: pixels do not fill {width}x{height}"))?;
    Ok(Arc::new(RenderImage::new(SmallVec::from_elem(
        Frame::new(buffer),
        1,
    ))))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Grid {
    columns: u16,
    rows: u16,
    scale_factor: f32,
}

impl Grid {
    fn fit(size: Size<Pixels>, scale_factor: f32) -> Self {
        let columns = (size.width / CELL_WIDTH).floor().max(1.);
        let rows = (size.height / CELL_HEIGHT).floor().max(1.);
        Self {
            columns: columns.min(f32::from(u16::MAX)) as u16,
            rows: rows.min(f32::from(u16::MAX)) as u16,
            scale_factor,
        }
    }

    /// The cell size in device pixels, so the page renders at the display resolution.
    fn cell_pixels(&self) -> (u32, u32) {
        let width = f32::from(CELL_WIDTH) * self.scale_factor;
        let height = f32::from(CELL_HEIGHT) * self.scale_factor;
        (width.round() as u32, height.round() as u32)
    }

    fn pty_size(&self) -> PtySize {
        let (cell_width, cell_height) = self.cell_pixels();
        PtySize {
            rows: self.rows,
            cols: self.columns,
            pixel_width: (u32::from(self.columns) * cell_width).min(u32::from(u16::MAX)) as u16,
            pixel_height: (u32::from(self.rows) * cell_height).min(u32::from(u16::MAX)) as u16,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct KittyPlacement {
    image_id: u32,
    image_generation: u64,
    z: i32,
    column: i32,
    row: i32,
    columns: u32,
    rows: u32,
}

impl KittyPlacement {
    fn bounds(&self, origin: Point<Pixels>) -> Bounds<Pixels> {
        Bounds::new(
            origin + point(CELL_WIDTH * self.column as f32, CELL_HEIGHT * self.row as f32),
            size(
                CELL_WIDTH * self.columns as f32,
                CELL_HEIGHT * self.rows as f32,
            ),
        )
    }
}

struct ShownImage {
    generation: u64,
    image: Arc<RenderImage>,
}

#[derive(Clone)]
struct ShownPlacement {
    placement: KittyPlacement,
    image: Arc<RenderImage>,
}
