//! How the lists that were left are found again on the way "back".

use leptos::ev::popstate;
use leptos::prelude::*;
use leptos_router::location::Url;
use std::collections::HashMap;

/// Path and query of the page that the router shows.
pub fn address(url: &Url) -> String {
    match url.search() {
        "" => url.path().to_string(),
        query => format!("{}?{query}", url.path()),
    }
}

/// Path and query in the browser's address bar.
pub fn address_shown() -> String {
    let at = window().location();
    at.pathname().unwrap_or_default() + &at.search().unwrap_or_default()
}

/// Of the pages with one kind of list, how (`P`) each was left, by address.
pub struct Places<P: 'static> {
    left: StoredValue<HashMap<String, P>>,
    /// Where the browser's "back" or "forward" has just led.
    back_to: StoredValue<Option<String>>,
}

impl<P> Clone for Places<P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P> Copy for Places<P> {}

impl<P: Send + Sync + 'static> Places<P> {
    pub fn new() -> Self {
        let back_to = StoredValue::new(None);
        window_event_listener(popstate, move |_| back_to.set_value(Some(address_shown())));
        Places {
            left: StoredValue::new(HashMap::new()),
            back_to,
        }
    }

    pub fn leave(&self, address: String, place: P) {
        self.left.update_value(|l| {
            l.insert(address, place);
        });
    }

    /// How `address` was left, if "back" led there.
    pub fn on_return(&self, address: &str) -> Option<P> {
        let back_to = self.back_to.try_update_value(Option::take)??;
        (back_to == address)
            .then(|| self.left.try_update_value(|l| l.remove(address)))
            .flatten()?
    }

    /// The page is gone: what led to it leads nowhere any more.
    pub fn forget_return(&self) {
        self.back_to.set_value(None);
    }
}
