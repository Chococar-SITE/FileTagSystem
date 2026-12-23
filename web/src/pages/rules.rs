//! Rules that tag items by their names (§5.13), on the classification page.

use crate::api;
use crate::app::{notice, vocab};
use crate::components::{Apply, StorageSelect, TagPicker};
use crate::focus::{focus_in, focus_lost, focus_on, pass_focus};
use crate::latest::latest;
use crate::util::crumb_label;
use filetag_shared::{NameTest, RulePreview, TagRule, TagRuleInput, ValueHit};
use leptos::html;
use leptos::prelude::*;
use leptos::task::spawn_local;

const TESTS: [(NameTest, &str); 4] = [
    (NameTest::Contains, "名稱包含"),
    (NameTest::StartsWith, "名稱開頭是"),
    (NameTest::EndsWith, "名稱結尾是"),
    (NameTest::Extension, "副檔名是"),
];

/// Value of the option, files, folders, label.
const KINDS: [(&str, bool, bool, &str); 3] = [
    ("files", true, false, "檔案"),
    ("folders", false, true, "資料夾"),
    ("both", true, true, "檔案和資料夾"),
];

/// What a rule looks for, in words.
pub fn describe(rule: &TagRuleInput, storage: Option<&str>) -> String {
    let place = match (storage, &*rule.folder) {
        (None, _) => "所有儲存空間".to_string(),
        (Some(s), "") => format!("「{s}」"),
        (Some(s), folder) => format!("「{s}」的「{folder}」"),
    };
    let kind = KINDS
        .iter()
        .find(|k| (k.1, k.2) == (rule.files, rule.folders));
    let test = TESTS.iter().find(|t| t.0 == rule.test);
    let (kind, test) = (kind.map_or("", |k| k.3), test.map_or("", |t| t.1));
    format!("{place}裡{test}「{}」的{kind}", rule.text)
}

fn value_label(v: &ValueHit) -> String {
    let label = crumb_label(&v.breadcrumb, &v.value.value);
    format!("{}：{label}", v.field_type_name)
}

/// Loaded once it is opened.
#[component]
pub fn Rules() -> impl IntoView {
    let open = RwSignal::new(false);
    view! {
        <details class="card guide rules" on:toggle=move |ev| {
            let d: web_sys::HtmlDetailsElement = event_target(&ev);
            open.set(d.open());
        }>
            <summary>"⚙ 依名稱自動貼標籤"</summary>
            <Show when=move || open.get()><RuleList/></Show>
        </details>
    }
}

#[component]
fn RuleList() -> impl IntoView {
    let vocab = vocab();
    let version = RwSignal::new(0u32);
    // Deleting a field takes its rules away.
    let rules = latest(
        move || vocab.types.get(),
        version,
        |_| async { api::tag_rules().await },
    );
    let creating = RwSignal::new(false);
    let close = Callback::new(move |()| {
        creating.set(false);
        focus_back(".rule-add".into());
    });
    view! {
        <p class="hint">"每次掃描後，新出現的項目（包括改了名稱的）只要符合規則就會貼上標籤。手動貼的標籤永遠優先：規則不會取代或移除任何標籤；手動移除的，下次掃描也不會再貼回來。"</p>
        {move || match rules.get() {
            None => view! { <p class="hint">"載入中…"</p> }.into_any(),
            Some(Err(e)) => view! {
                <p class="error" role="alert">{e.to_string()}" "<button class="btn small" on:click=move |_| version.update(|v| *v += 1)>"重試"</button></p>
            }.into_any(),
            Some(Ok(list)) if list.is_empty() => view! { <p class="hint">"還沒有規則。"</p> }.into_any(),
            Some(Ok(list)) => view! {
                <ul class="rule-list">{list.into_iter().map(|r| view! { <RuleLine r=r version=version/> }).collect_view()}</ul>
            }.into_any(),
        }}
        <Show when=move || !creating.get()>
            <button class="btn small rule-add" on:click=move |_| creating.set(true)>"＋ 新增規則"</button>
        </Show>
        <Show when=move || creating.get()><RuleForm version=version close=close/></Show>
    }
}

/// Once the page has changed, unless somebody has gone on elsewhere meanwhile.
fn focus_back(css: String) {
    request_animation_frame(move || {
        if focus_lost() {
            focus_on(&css);
        }
    });
}

#[derive(Clone, Copy, PartialEq)]
enum Ask {
    Apply,
    Delete,
}

#[component]
fn RuleLine(r: TagRule, version: RwSignal<u32>) -> impl IntoView {
    let notice = notice();
    let id = r.id;
    let ask = RwSignal::new(None::<Ask>);
    let busy = RwSignal::new(false);
    let close = move |asked: Ask| {
        ask.set(None);
        let button = match asked {
            Ask::Apply => ".btn",
            Ask::Delete => ".btn.danger",
        };
        focus_back(format!("#rule-{id} {button}"));
    };
    let what = describe(&r.rule, r.storage_name.as_deref());
    let label = |verb: &str| format!("{verb}：{what}");
    let (apply_label, delete_label) = (label("套用到現有項目"), label("刪除"));
    let apply = move |_| {
        busy.set(true);
        spawn_local(async move {
            let answer = api::apply_tag_rule(id).await;
            match answer {
                Ok(n) => notice.ok(format!("已貼上 {} 個標籤", n.count)),
                Err(e) => notice.err(e),
            }
            // Otherwise the page is gone.
            if busy.try_set(false).is_none() {
                close(Ask::Apply);
            }
        });
    };
    let delete = move |ev: web_sys::MouseEvent| {
        pass_focus(&ev, ".rule-list .btn.small", ".rule-add");
        spawn_local(async move {
            match api::delete_tag_rule(id).await {
                Ok(()) => notice.ok("已刪除規則"),
                Err(e) => notice.err(e),
            }
            let _ = version.try_update(|v| *v += 1);
        });
    };
    view! {
        <li id=format!("rule-{id}")>
            <div class="row">
                <span class="long">{what}" → "<b>{value_label(&r.value)}</b></span>
                <button class="btn small" aria-label=apply_label disabled=move || busy.get() || !r.works on:click=move |_| ask.set(Some(Ask::Apply))>"套用到現有項目"</button>
                <button class="btn small danger" aria-label=delete_label disabled=move || busy.get() on:click=move |_| ask.set(Some(Ask::Delete))>"刪除"</button>
            </div>
            {(!r.works).then(|| view! {
                <p class="warning">"⚠ 這條規則目前沒有作用：建立它的人已停用、已刪除，或不再有權限。要繼續使用，請刪除後重新建立。"</p>
            })}
            {move || ask.get().map(|a| match a {
                Ask::Apply => view! {
                    <div class="confirm">
                        <p>"為所有已知、符合條件的項目貼上標籤；已有這個欄位的單選值，或已從上層資料夾繼承的會略過。注意：曾經手動移除這個標籤的項目也會再貼上。"</p>
                        <button class="btn primary" disabled=move || busy.get() on:click=apply>{move || if busy.get() { "套用中…" } else { "確定套用" }}</button>
                        <button class="btn ghost" disabled=move || busy.get() on:click=move |_| close(a)>"取消"</button>
                    </div>
                }.into_any(),
                Ask::Delete => view! {
                    <div class="confirm">
                        <p>"只刪除規則；它已經貼上的標籤會保留。"</p>
                        <button class="btn danger" on:click=delete>"確定刪除"</button>
                        <button class="btn ghost" on:click=move |_| close(a)>"取消"</button>
                    </div>
                }.into_any(),
            })}
        </li>
    }
}

#[component]
fn RuleForm(version: RwSignal<u32>, close: Callback<()>) -> impl IntoView {
    let notice = notice();
    let draft = RwSignal::new(TagRuleInput {
        files: true,
        ..Default::default()
    });
    let value = RwSignal::new(None::<ValueHit>);
    // With what was asked: it says nothing about anything else.
    let preview = RwSignal::new(None::<(TagRuleInput, RulePreview)>);
    let busy = RwSignal::new(false);
    let storages = LocalResource::new(api::storages);
    let form = NodeRef::<html::Div>::new();
    form.on_load(|f| focus_in(&f, "select"));
    let pick = Callback::new(move |()| -> Apply {
        Box::new(move |v: ValueHit| {
            let _ = draft.try_update(|d| d.field_value_id = v.value.id);
            let _ = value.try_set(Some(v));
        })
    });
    let try_out = move |_| {
        let rule = draft.get_untracked();
        if rule.field_value_id == 0 {
            return notice.err("請先選擇要貼上的標籤");
        }
        busy.set(true);
        spawn_local(async move {
            match api::preview_tag_rule(&rule).await {
                Ok(p) => {
                    let _ = preview.try_set(Some((rule, p)));
                }
                Err(e) => notice.err(e),
            }
            let _ = busy.try_set(false);
        });
    };
    let create = move |_| {
        let Some((rule, _)) = preview.get_untracked() else {
            return;
        };
        busy.set(true);
        spawn_local(async move {
            match api::create_tag_rule(&rule).await {
                Ok(_) => {
                    notice.ok("已建立規則");
                    let _ = version.try_update(|v| *v += 1);
                    close.try_run(());
                }
                Err(e) => notice.err(e),
            }
            let _ = busy.try_set(false);
        });
    };
    view! {
        <div class="stack rule-form" role="group" aria-label="新增規則" node_ref=form>
            <div class="row">
                <StorageSelect storages=storages label="儲存空間" none="所有儲存空間"
                    value=Signal::derive(move || draft.with(|d| d.storage_id))
                    on_pick=Callback::new(move |id: Option<i64>| draft.update(|d| {
                        d.storage_id = id;
                        d.folder.clear();
                    }))/>
                <Show when=move || draft.with(|d| d.storage_id.is_some())>
                    <input class="long" aria-label="資料夾" placeholder="只限這個資料夾裡（可留空），如 Projects/GameA"
                        prop:value=move || draft.with(|d| d.folder.clone())
                        on:input=move |ev| draft.update(|d| d.folder = event_target_value(&ev))/>
                </Show>
            </div>
            <div class="row">
                <select aria-label="對象" on:change=move |ev| {
                    let chosen = event_target_value(&ev);
                    if let Some(k) = KINDS.iter().find(|k| k.0 == chosen) {
                        draft.update(|d| (d.files, d.folders) = (k.1, k.2));
                    }
                }>
                    {KINDS.map(|k| view! { <option value=k.0>{k.3}</option> }).collect_view()}
                </select>
                <select aria-label="條件" on:change=move |ev| {
                    if let Some(t) = NameTest::parse(&event_target_value(&ev)) {
                        draft.update(|d| d.test = t);
                    }
                }>
                    {TESTS.map(|(t, label)| view! { <option value=t.as_str()>{label}</option> }).collect_view()}
                </select>
                <input class="long" aria-label="文字"
                    placeholder=move || if draft.with(|d| d.test == NameTest::Extension) { "如 cbz, zip, tar.gz" } else { "不分大小寫" }
                    prop:value=move || draft.with(|d| d.text.clone())
                    on:input=move |ev| draft.update(|d| d.text = event_target_value(&ev))/>
            </div>
            <p class="rule-value">"貼上標籤："{move || match value.get() {
                Some(v) => view! { <b>{value_label(&v)}</b> }.into_any(),
                None => view! { <span class="muted">"（請在下面選擇）"</span> }.into_any(),
            }}</p>
            <TagPicker on_pick=pick action_label="選擇"/>
            <div role="status">
                {move || preview.get().filter(|_| previewed(preview, draft)).map(|(_, p)| view! {
                    <p>{format!("已知的項目中有 {} 個符合", p.count)}{(p.count > 0).then(|| format!("，套用時會貼上其中 {} 個", p.new))}"。"</p>
                    <ul class="small rule-matches">{p.first.iter().map(|m| view! { <li>{format!("{}：{}", m.storage, m.path)}</li> }).collect_view()}</ul>
                    {(p.count > p.first.len() as i64).then(|| view! { <p class="hint">{format!("只列出前 {} 個。", p.first.len())}</p> })}
                    <p class="hint">"規則建立後，只會自動處理之後新出現的項目；現有的項目請按「套用到現有項目」。"</p>
                })}
            </div>
            <div class="row">
                <button class="btn" class:primary=move || !previewed(preview, draft) disabled=move || busy.get() on:click=try_out>{move || if busy.get() { "請稍候…" } else { "預覽" }}</button>
                <Show when=move || previewed(preview, draft)>
                    <button class="btn primary" disabled=move || busy.get() on:click=create>"建立規則"</button>
                </Show>
                <button class="btn ghost" on:click=move |_| close.run(())>"取消"</button>
            </div>
        </div>
    }
}

/// The rule in the form is the one that was tried out.
fn previewed(
    preview: RwSignal<Option<(TagRuleInput, RulePreview)>>,
    draft: RwSignal<TagRuleInput>,
) -> bool {
    preview.with(|p| {
        p.as_ref()
            .is_some_and(|(asked, _)| draft.with(|d| d == asked))
    })
}
