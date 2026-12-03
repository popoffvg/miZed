use std::{
    cell::RefCell,
    io::Write,
    rc::Rc,
    sync::{Arc, Mutex},
};

use gpui::{px, size};
use libghostty_vt::key::Key;

use super::{
    Grid, KittyPlacement, PtyInput, new_terminal, render_image, terminal_input::terminal_key,
    visible_placements,
};

/// A red pixel and a blue pixel, as kitty graphics RGBA bytes in base64.
const RED_THEN_BLUE_RGBA: &str = "/wAA/wAA//8=";

#[derive(Clone, Default)]
struct PtyReplies(Arc<Mutex<Vec<u8>>>);

impl Write for PtyReplies {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock replies").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn pty_input(replies: PtyReplies) -> PtyInput {
    Rc::new(RefCell::new(Box::new(replies)))
}

fn test_grid() -> Grid {
    Grid::fit(size(px(80.), px(48.)), 2.)
}

#[test]
fn grid_holds_only_whole_cells() {
    let pane = size(px(805.), px(490.));

    let grid = Grid::fit(pane, 2.);

    assert_eq!((grid.columns, grid.rows), (100, 30));
}

#[test]
fn cell_pixels_follow_the_display_scale() {
    let grid = Grid::fit(size(px(800.), px(480.)), 2.);

    let cell_pixels = grid.cell_pixels();

    assert_eq!(cell_pixels, (16, 32));
}

#[test]
fn letters_digits_and_named_keys_map_to_terminal_keys() {
    let names = ["a", "z", "0", "9", "enter", "["];

    let keys = names.map(terminal_key);

    assert_eq!(
        keys,
        [
            Some(Key::A),
            Some(Key::Z),
            Some(Key::Digit0),
            Some(Key::Digit9),
            Some(Key::Enter),
            Some(Key::BracketLeft),
        ]
    );
}

#[test]
fn unknown_key_stays_with_mized() {
    let name = "volumeup";

    let key = terminal_key(name);

    assert_eq!(key, None);
}

#[test]
fn kitty_graphics_probe_gets_an_ok_reply() {
    let replies = PtyReplies::default();
    let mut terminal =
        new_terminal(test_grid(), pty_input(replies.clone())).expect("create terminal");

    terminal.vt_write(b"\x1b_Gi=4207,a=q,t=d,f=24,s=1,v=1;AAAA\x1b\\");

    let reply = String::from_utf8_lossy(&replies.0.lock().expect("lock replies")).into_owned();
    assert!(reply.contains("Gi=4207;OK"), "reply was {reply:?}");
}

#[test]
fn transmitted_rgba_image_is_placed_at_the_cursor_and_shown_as_bgra() {
    let mut terminal =
        new_terminal(test_grid(), pty_input(PtyReplies::default())).expect("create terminal");

    terminal.vt_write(
        format!("\x1b_Ga=T,f=32,s=2,v=1,t=d,i=7,C=1,q=2;{RED_THEN_BLUE_RGBA}\x1b\\").as_bytes(),
    );

    let placements = visible_placements(&terminal).expect("read placements");
    let image = render_image(&terminal, 7).expect("render image");
    assert_eq!(
        placements
            .iter()
            .map(|placement| (placement.image_id, placement.column, placement.row))
            .collect::<Vec<_>>(),
        vec![(7, 0, 0)]
    );
    assert_eq!(
        image.as_bytes(0),
        Some(&[0, 0, 255, 255, 255, 0, 0, 255][..])
    );
}

#[test]
fn placement_bounds_follow_its_grid_cells() {
    let placement = KittyPlacement {
        image_id: 1,
        image_generation: 1,
        z: 0,
        column: 2,
        row: -1,
        columns: 10,
        rows: 3,
    };

    let bounds = placement.bounds(gpui::point(px(100.), px(50.)));

    assert_eq!(
        bounds,
        gpui::Bounds::new(gpui::point(px(116.), px(34.)), size(px(80.), px(48.)))
    );
}
