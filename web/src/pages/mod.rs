mod account;
mod admin;
mod admin_passkey;
mod browser;
mod code;
mod database;
mod first_passkey;
mod login;
mod missing;
mod rules;
mod search;
mod setup;
mod tags;

pub use account::AccountPage;
pub use admin::AdminPage;
pub use browser::{BrowserPage, FolderPlace};
pub use code::CodePage;
pub use first_passkey::FirstPasskeyPage;
pub use login::LoginPage;
pub use missing::MissingPage;
pub use search::{SearchPage, SearchPlace};
pub use setup::SetupPage;
pub use tags::TagsPage;

/// Resolves after `ms` milliseconds (browser timer).
pub async fn sleep(ms: i32) {
    let p = js_sys::Promise::new(&mut |resolve, _| {
        let _ = web_sys::window()
            .expect("window")
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(p).await;
}
