//! Colours, font and buttons.
use gpui::{prelude::*, *};

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    pub bg: u32,
    pub side: u32,
    pub line: u32,
    pub fg: u32,
    pub dim: u32,
    pub hover: u32,
    pub on: u32,
    pub bad: u32,
}
const LIGHT: Palette = Palette {
    dark: false,
    bg: 0xffffff,
    side: 0xf4f5f7,
    line: 0xdddfe4,
    fg: 0x1c1f24,
    dim: 0x6b7280,
    hover: 0xe9ecf1,
    on: 0xd3e3fd,
    bad: 0xb42318,
};
const DARK: Palette = Palette {
    dark: true,
    bg: 0x17191d,
    side: 0x1f2227,
    line: 0x30343b,
    fg: 0xe6e8eb,
    dim: 0x9aa1ac,
    hover: 0x2a2e35,
    on: 0x274472,
    bad: 0xff8a80,
};

/// Dark or light, if the user has said so; else like the system.
struct Chosen(bool);
impl Global for Chosen {}

pub fn palette(window: &Window, cx: &App) -> Palette {
    let system = || {
        matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        )
    };
    match cx.try_global::<Chosen>().map_or_else(system, |c| c.0) {
        true => DARK,
        false => LIGHT,
    }
}

pub fn choose(dark: bool, cx: &mut App) {
    cx.set_global(Chosen(dark));
    cx.refresh_windows();
}

pub const FONT: &str = if cfg!(windows) {
    "Microsoft JhengHei UI"
} else if cfg!(target_os = "macos") {
    "PingFang TC"
} else {
    "Noto Sans CJK TC"
};

pub fn button(id: &'static str, text: &'static str, on: bool, p: Palette) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .px_3()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(p.hover)))
        .when(on, |s| s.bg(rgb(p.on)))
        .child(text)
}
