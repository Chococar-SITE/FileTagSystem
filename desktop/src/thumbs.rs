//! Pictures decoded at the size they are shown, and dropped again: the pixels
//! here, and the copy on the graphics card (`cx.drop_image`).
use crate::{browser::Browser, local::Client};
use gpui::{App, Context, RenderImage, Task, Window};
use std::{collections::HashMap, sync::Arc};

/// How many stay when they are out of view.
const KEEP: usize = 80;

enum Slot {
    Loading(#[allow(dead_code)] Task<()>),
    Ready(Arc<RenderImage>),
    /// Not a picture, or one that cannot be read.
    Failed,
}

#[derive(Default)]
pub struct Thumbs {
    slots: HashMap<String, (u64, Slot)>,
    clock: u64,
}

fn decode(data: &[u8]) -> Option<RenderImage> {
    let mut img = image::load_from_memory(data).ok()?.into_rgba8();
    // GPUI wants BGRA.
    for p in img.pixels_mut() {
        p.0.swap(0, 2);
    }
    Some(RenderImage::new([image::Frame::new(img)]))
}

impl Thumbs {
    pub fn next_frame(&mut self) {
        self.clock += 1;
    }
    #[cfg(test)]
    pub fn counts(&self) -> (usize, usize) {
        let is = |f: fn(&Slot) -> bool| self.slots.values().filter(|(_, s)| f(s)).count();
        (
            is(|s| matches!(s, Slot::Loading(_))),
            is(|s| matches!(s, Slot::Ready(_))),
        )
    }
    pub fn get(
        &mut self,
        client: &Arc<Client>,
        rt: &tokio::runtime::Handle,
        sid: i64,
        path: &str,
        cx: &mut Context<Browser>,
    ) -> Option<Arc<RenderImage>> {
        if let Some((used, slot)) = self.slots.get_mut(path) {
            *used = self.clock;
            return match slot {
                Slot::Ready(i) => Some(i.clone()),
                _ => None,
            };
        }
        let (c, p, key) = (client.clone(), path.to_string(), path.to_string());
        let work = rt.spawn(async move {
            let data = c.thumb(sid, &p).await.ok()?;
            tokio::task::spawn_blocking(move || decode(&data))
                .await
                .ok()?
        });
        let task = cx.spawn(async move |this, cx| {
            let img = work.await.ok().flatten();
            this.update(cx, |v, cx| {
                if let Some(s) = v.thumbs.slots.get_mut(&key) {
                    s.1 = img.map_or(Slot::Failed, |i| Slot::Ready(Arc::new(i)));
                    cx.notify();
                }
            })
            .ok();
        });
        self.slots
            .insert(path.into(), (self.clock, Slot::Loading(task)));
        None
    }
    /// Drops what was not shown for the longest time, down to `KEEP`.
    pub fn evict(&mut self, window: &mut Window, cx: &mut App) {
        if self.slots.len() <= KEEP {
            return;
        }
        let mut old: Vec<(u64, String)> = self
            .slots
            .iter()
            .filter(|(_, (used, _))| *used + 1 < self.clock)
            .map(|(k, (used, _))| (*used, k.clone()))
            .collect();
        old.sort_unstable();
        old.truncate(self.slots.len() - KEEP);
        for (_, k) in old {
            if let Some((_, Slot::Ready(i))) = self.slots.remove(&k) {
                cx.drop_image(i, Some(window));
            }
        }
    }
}
