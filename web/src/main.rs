//! FileTagSystem web UI: Leptos (client-side rendered), talking to the Rust
//! API with httpOnly session cookies.

mod api;
mod app;
mod components;
mod focus;
mod latest;
mod pages;
mod passkey;
mod places;
mod player;
mod util;

fn main() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(app::App);
}
