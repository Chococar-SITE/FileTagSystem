//! Loading what the page shows: only the answer to the newest question counts.

use leptos::prelude::*;
use leptos::task::spawn_local;
use std::future::Future;

/// What `ask` answers to `question`; `None` while a new question is open.
/// Raising `version` asks the same again and keeps the old answer meanwhile.
///
/// `LocalResource` asks one question after the other, so a folder on a disk
/// that hangs would keep all others from opening, and it goes on showing the
/// answer to the previous question: another folder's files, ready to be tagged.
pub fn latest<Q, A, F>(
    question: impl Fn() -> Q + 'static,
    version: RwSignal<u32>,
    ask: impl Fn(Q) -> F + 'static,
) -> RwSignal<Option<A>>
where
    Q: Clone + PartialEq + 'static,
    A: Send + Sync + 'static,
    F: Future<Output = A> + 'static,
{
    let answer = RwSignal::new(None);
    let turn = StoredValue::new(0u32);
    Effect::new(move |before: Option<Q>| {
        let q = question();
        version.track();
        if before.is_some_and(|b| b != q) {
            answer.set(None);
        }
        let this = turn.get_value().wrapping_add(1);
        turn.set_value(this);
        let asked = ask(q.clone());
        spawn_local(async move {
            let a = asked.await;
            // Otherwise outdated, or the page is gone.
            if turn.try_get_value() == Some(this) {
                answer.set(Some(a));
            }
        });
        q
    });
    answer
}
