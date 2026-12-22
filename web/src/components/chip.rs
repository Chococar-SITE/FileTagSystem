use crate::util::{crumb_label, search_href};
use filetag_shared::TagChip;
use leptos::ev::MouseEvent;
use leptos::prelude::*;

/// One tag: `欄位 › 父 / 子`. Clicking opens the search for that value (§5.6);
/// inherited tags are dimmed; direct ones may offer ×.
#[component]
pub fn Chip(
    chip: TagChip,
    #[prop(optional)] on_remove: Option<Callback<MouseEvent>>,
    #[prop(optional)] compact: bool,
) -> impl IntoView {
    let label = crumb_label(&chip.breadcrumb, &chip.value);
    let title = if chip.inherited {
        format!("{}：{}（繼承自上層資料夾）", chip.field_type_name, label)
    } else {
        format!("{}：{}", chip.field_type_name, label)
    };
    let remove = format!("移除 {label}");
    let shown = if compact { chip.value.clone() } else { label };
    view! {
        <span class="chip" class:inherited=chip.inherited title=title>
            <a class="chip-link" href=search_href(chip.field_type_id, chip.value_id)>
                <span class="chip-field">{chip.field_type_name.clone()}</span>
                <span class="chip-value">{shown}</span>
            </a>
            {on_remove.map(|cb| view! {
                <button class="chip-x" title="移除" aria-label=remove on:click=move |ev| { ev.stop_propagation(); cb.run(ev) }>"×"</button>
            })}
        </span>
    }
}

#[component]
pub fn ChipList(chips: Vec<TagChip>, #[prop(optional)] compact: bool) -> impl IntoView {
    view! {
        <span class="chips">
            {chips.into_iter().map(|c| view! { <Chip chip=c compact=compact/> }).collect_view()}
        </span>
    }
}
