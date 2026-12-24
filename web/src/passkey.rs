//! Asks the browser for a passkey (WebAuthn, §6.5): turns the server's question
//! into what `navigator.credentials` wants, and its answer into JSON.

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use filetag_shared::{passkey_domain, NewPasskey, PasskeyAssertion};
use js_sys::{Array, Object, Reflect, Uint8Array};
use leptos::prelude::{window, LocalStorage, StoredValue};
use serde_json::Value;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortController, AbortSignal, AuthenticatorAssertionResponse, AuthenticatorAttestationResponse,
    CredentialCreationOptions, CredentialRequestOptions, CredentialsContainer, DomException,
    PublicKeyCredential,
};

/// Why there is no passkey.
#[derive(Debug)]
pub enum Failed {
    /// The user would rather not, took too long, or has none here: browsers do
    /// not say which.
    Cancelled,
    Because(&'static str),
}

/// Why this page cannot use passkeys, if so.
pub fn unavailable() -> Option<&'static str> {
    let origin = window().location().origin().unwrap_or_default();
    if passkey_domain(&origin).is_none() {
        Some("目前的網址不能使用 Passkey：必須以 https 與網域名稱開啟本站（這台電腦自己的 http://localhost 也可以），http 或 IP 位址都不行。")
    } else if !Reflect::has(&window(), &"PublicKeyCredential".into()).unwrap_or(false) {
        Some("這個瀏覽器不支援 Passkey。")
    } else {
        None
    }
}

fn unexpected(_: JsValue) -> Failed {
    Failed::Because("瀏覽器無法使用 Passkey，請改用密碼登入或換一個瀏覽器")
}

/// `question` as a JavaScript object, with the parts at `binary` as bytes.
fn options(question: &Value, binary: &[&str]) -> Result<Object, Failed> {
    let object = js_sys::JSON::parse(&question.to_string()).map_err(unexpected)?;
    for path in binary {
        let (parent, key) = match path.split_once('.') {
            Some((parent, key)) => (Reflect::get(&object, &parent.into()), key),
            None => (Ok(object.clone()), *path),
        };
        to_bytes(&parent.map_err(unexpected)?, key)?;
    }
    for key in ["excludeCredentials", "allowCredentials"] {
        let list = Reflect::get(&object, &key.into()).ok();
        if let Some(list) = list.and_then(|l| l.dyn_into::<Array>().ok()) {
            for known in list.iter() {
                to_bytes(&known, "id")?;
            }
        }
    }
    Ok(object.unchecked_into())
}

fn to_bytes(object: &JsValue, key: &str) -> Result<(), Failed> {
    let text = Reflect::get(object, &key.into()).map_err(unexpected)?;
    let bytes = B64URL.decode(text.as_string().unwrap_or_default());
    let bytes = bytes.map_err(|_| unexpected(JsValue::NULL))?;
    Reflect::set(object, &key.into(), &Uint8Array::from(&bytes[..])).map_err(unexpected)?;
    Ok(())
}

fn text(bytes: &js_sys::ArrayBuffer) -> String {
    B64URL.encode(Uint8Array::new(bytes).to_vec())
}

/// Takes the browser's question back once this is dropped, with the page that
/// has asked.
pub struct WhileHere(AbortController);

impl WhileHere {
    pub fn new() -> StoredValue<Self, LocalStorage> {
        let abort = AbortController::new().expect("as old as WebAssembly");
        StoredValue::new_local(WhileHere(abort))
    }
    pub fn signal(&self) -> AbortSignal {
        self.0.signal()
    }
}

impl Drop for WhileHere {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn container() -> CredentialsContainer {
    window().navigator().credentials()
}

async fn answer(asked: Result<js_sys::Promise, JsValue>) -> Result<PublicKeyCredential, Failed> {
    let asked = JsFuture::from(asked.map_err(unexpected)?);
    asked.await.map(JsCast::unchecked_into).map_err(|e| {
        let name = e.dyn_ref::<DomException>().map(DomException::name);
        match name.as_deref() {
            Some("NotAllowedError" | "AbortError") => Failed::Cancelled,
            Some("InvalidStateError") => {
                Failed::Because("這個裝置（或密碼管理器）已經有這個帳號的 Passkey")
            }
            Some("NotSupportedError" | "ConstraintError") => Failed::Because(
                "這個裝置無法建立所需的 Passkey；請先設定螢幕鎖定或 PIN，或改用其他裝置",
            ),
            _ => unexpected(e),
        }
    })
}

/// Has the user make a passkey called `name`.
pub async fn make(
    question: &Value,
    name: String,
    signal: AbortSignal,
) -> Result<NewPasskey, Failed> {
    let ask = CredentialCreationOptions::new();
    ask.set_signal(&signal);
    let options = options(question, &["challenge", "user.id"])?;
    ask.set_public_key(options.unchecked_ref());
    let made = answer(container().create_with_options(&ask)).await?;
    let response: AuthenticatorAttestationResponse = made.response().unchecked_into();
    Ok(NewPasskey {
        name,
        client_data: text(&response.client_data_json()),
        attestation: text(&response.attestation_object()),
    })
}

/// Has the user sign with a passkey, to sign in or to agree to something.
pub async fn sign(question: &Value, signal: AbortSignal) -> Result<PasskeyAssertion, Failed> {
    let ask = CredentialRequestOptions::new();
    ask.set_signal(&signal);
    ask.set_public_key(options(question, &["challenge"])?.unchecked_ref());
    let signed = answer(container().get_with_options(&ask)).await?;
    let response: AuthenticatorAssertionResponse = signed.response().unchecked_into();
    Ok(PasskeyAssertion {
        id: text(&signed.raw_id()),
        client_data: text(&response.client_data_json()),
        authenticator_data: text(&response.authenticator_data()),
        signature: text(&response.signature()),
        user_handle: response
            .user_handle()
            .as_ref()
            .map(text)
            .unwrap_or_default(),
    })
}
