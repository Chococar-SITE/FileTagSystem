//! Choosing one of the storages.

use crate::api::ApiResult;
use filetag_shared::Storage;
use leptos::prelude::*;

/// `none` is the choice for no storage. In place of a list that could not be
/// read, it says why.
#[component]
pub fn StorageSelect(
    storages: LocalResource<ApiResult<Vec<Storage>>>,
    label: &'static str,
    none: &'static str,
    #[prop(optional)] required: bool,
    #[prop(into)] value: Signal<Option<i64>>,
    on_pick: Callback<Option<i64>>,
) -> impl IntoView {
    let error = Memo::new(move |_| storages.get().and_then(Result::err).map(|e| e.to_string()));
    let list = move || storages.get().and_then(Result::ok).unwrap_or_default();
    move || {
        match error.get() {
        Some(e) => view! {
            <span class="error" role="alert">{e}" "
                <button class="btn small" type="button" on:click=move |_| storages.refetch()>"重試"</button></span>
        }
        .into_any(),
        None => view! {
            <select aria-label=label required=required on:change=move |ev| on_pick.run(event_target_value(&ev).parse().ok())>
                <option value="">{none}</option>
                // `selected`, not the select's value: the options arrive after it.
                {move || list().into_iter().map(|s| view! {
                    <option value=s.id.to_string() prop:selected=move || value.get() == Some(s.id)>{s.name}</option>
                }).collect_view()}
            </select>
        }
        .into_any(),
    }
    }
}
