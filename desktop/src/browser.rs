//! Folder tree, list, thumbnails and the field that narrows the list down.
use crate::{
    input::{Changed, TextInput},
    local::Client,
    look::{Palette, button, choose, palette},
    report, system,
    thumbs::Thumbs,
};
use filetag_shared::{FileEntry, Storage, paths};
use gpui::{prelude::*, *};
use std::{ops::Range, sync::Arc};
use tokio::runtime::Handle;

struct Node {
    path: String,
    name: SharedString,
    depth: usize,
    open: bool,
}

const READING: &str = "讀取中…";

/// One click opens a folder. The second of a double-click, which is what people
/// are used to, would hit whatever has taken its place.
fn first(click: &ClickEvent) -> bool {
    click.click_count() < 2
}

pub struct ChooseFolder;
impl EventEmitter<ChooseFolder> for Browser {}

pub struct Browser {
    client: Arc<Client>,
    rt: Handle,
    library: Storage,
    tree: Vec<Node>,
    at: String,
    /// Counts the folders asked for: only the last one is shown.
    asked: usize,
    /// The one being read now.
    reading: Option<String>,
    entries: Vec<FileEntry>,
    /// Those of `entries` that match the search field.
    shown: Vec<usize>,
    pub grid: bool,
    list_scroll: UniformListScrollHandle,
    grid_scroll: UniformListScrollHandle,
    pub thumbs: Thumbs,
    status: SharedString,
    pub search: Entity<TextInput>,
    fresh: bool,
}

impl Browser {
    pub fn new(client: Arc<Client>, rt: Handle, library: Storage, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| TextInput::new("在這個資料夾裡搜尋檔名…", cx));
        cx.subscribe(&search, |this, _, _: &Changed, cx| this.filter(cx))
            .detach();
        let root = Node {
            path: String::new(),
            name: library.name.clone().into(),
            depth: 0,
            open: false,
        };
        let mut this = Browser {
            client,
            rt,
            library,
            tree: vec![root],
            at: String::new(),
            asked: 0,
            reading: None,
            entries: vec![],
            shown: vec![],
            grid: false,
            list_scroll: UniformListScrollHandle::new(),
            grid_scroll: UniformListScrollHandle::new(),
            thumbs: Thumbs::default(),
            status: "".into(),
            search,
            fresh: true,
        };
        this.go(String::new(), cx);
        this
    }

    /// While something is being composed the list stays as it is: ㄓㄨㄥ is in
    /// no file's name.
    fn filter(&mut self, cx: &mut Context<Self>) {
        let field = self.search.read(cx);
        if field.marked() {
            self.status = "輸入中…".into();
            return cx.notify();
        }
        let want = field.text().trim().to_lowercase();
        let name = |e: &FileEntry| paths::file_name(&e.path).to_lowercase();
        self.shown = (0..self.entries.len())
            .filter(|&i| want.is_empty() || name(&self.entries[i]).contains(&want))
            .collect();
        self.status = match want.is_empty() {
            _ if self.reading.is_some() => READING.into(),
            true => format!("{} 個項目", self.shown.len()),
            false => format!(
                "{} 個項目中有 {} 個符合",
                self.entries.len(),
                self.shown.len()
            ),
        }
        .into();
        cx.notify();
    }

    #[cfg(test)]
    pub fn status(&self) -> &str {
        &self.status
    }
    #[cfg(test)]
    pub fn tree(&self) -> Vec<&str> {
        self.tree.iter().map(|n| n.path.as_str()).collect()
    }
    #[cfg(test)]
    pub fn names(&self) -> Vec<&str> {
        let name = |&i: &usize| paths::file_name(&self.entries[i].path);
        self.shown.iter().map(name).collect()
    }

    pub fn go(&mut self, path: String, cx: &mut Context<Self>) {
        if self.reading.as_ref() == Some(&path) {
            return;
        }
        // 100,000 files take seconds.
        self.reading = Some(path.clone());
        self.status = READING.into();
        cx.notify();
        self.asked += 1;
        let asked = self.asked;
        let (client, sid, p) = (self.client.clone(), self.library.id, path.clone());
        let work = self.rt.spawn(async move { client.list(sid, &p).await });
        cx.spawn(async move |this, cx| {
            let done = work.await;
            this.update(cx, |this, cx| {
                let last = asked == this.asked;
                if last {
                    this.reading = None;
                }
                match done.map_err(anyhow::Error::from).flatten() {
                    Ok(l) => {
                        this.expand(&path, &l.entries);
                        if !last {
                            return cx.notify();
                        }
                        this.entries = l.entries;
                        this.at = path;
                        this.filter(cx);
                        this.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
                        this.grid_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    }
                    Err(e) => {
                        report::line(&format!("無法讀取一個資料夾：{e:#}"));
                        if last {
                            this.status = format!("無法讀取這個資料夾：{e:#}").into();
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Shows the folders in `path` in the tree.
    fn expand(&mut self, path: &str, entries: &[FileEntry]) {
        let closed = |n: &Node| n.path == path && !n.open;
        let Some(ix) = self.tree.iter().position(closed) else {
            return;
        };
        self.tree[ix].open = true;
        let depth = self.tree[ix].depth + 1;
        let folders = entries.iter().filter(|e| e.is_dir).map(|e| Node {
            path: e.path.clone(),
            name: paths::file_name(&e.path).to_string().into(),
            depth,
            open: false,
        });
        self.tree.splice(ix + 1..ix + 1, folders);
    }

    /// A click in the tree: goes there, or closes it if already there.
    fn pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(n) = self.tree.get_mut(ix) else {
            return;
        };
        if !n.open || n.path != self.at {
            let path = n.path.clone();
            return self.go(path, cx);
        }
        n.open = false;
        let depth = n.depth;
        let below = &self.tree[ix + 1..];
        let len = below.iter().position(|m| m.depth <= depth);
        let end = ix + 1 + len.unwrap_or(below.len());
        self.tree.drain(ix + 1..end);
        cx.notify();
    }

    fn open_entry(&mut self, ix: usize, cx: &mut Context<Self>) {
        let entry = self.shown.get(ix).map(|&i| &self.entries[i]);
        if let Some(e) = entry.filter(|e| e.is_dir) {
            let path = e.path.clone();
            self.go(path, cx);
        }
    }

    fn row(&self, ix: usize, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let e = &self.entries[self.shown[ix]];
        let size = e.size_bytes.filter(|_| !e.is_dir).map(paths::format_size);
        let when = e.modified_at_fs.as_deref().and_then(system::local_time);
        div()
            .id(ix)
            .h(px(28.))
            .w_full()
            .px_3()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(rgb(p.line))
            .hover(|s| s.bg(rgb(p.hover)))
            .when(e.is_dir, |d| d.cursor_pointer())
            .child(div().w(px(16.)).child(if e.is_dir { "▸" } else { "·" }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(paths::file_name(&e.path).to_string()),
            )
            .child(
                div()
                    .w(px(90.))
                    .text_color(rgb(p.dim))
                    .child(size.unwrap_or_default()),
            )
            .child(
                div()
                    .w(px(140.))
                    .text_color(rgb(p.dim))
                    .child(when.unwrap_or_default()),
            )
            .on_click(cx.listener(move |this, click, _, cx| {
                if first(click) {
                    this.open_entry(ix, cx)
                }
            }))
    }

    fn cell(&mut self, ix: usize, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.shown.get(ix).map(|&i| &self.entries[i]) else {
            return div().flex_1().into_any_element(); // the last row is not full
        };
        let name = paths::file_name(&e.path);
        let kind = match name.rsplit_once('.') {
            _ if e.is_dir => "資料夾".into(),
            Some((_, end)) if end.len() < 8 => end.to_uppercase(),
            _ => String::new(),
        };
        let (name, dir) = (name.to_string(), e.is_dir);
        let picture = (!dir)
            .then(|| {
                self.thumbs
                    .get(&self.client, &self.rt, &self.library, &e.path, cx)
            })
            .flatten();
        let frame = div()
            .h(px(130.))
            .w_full()
            .rounded_md()
            .overflow_hidden()
            .bg(rgb(p.side))
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(p.dim));
        div()
            .id(ix)
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .p_2()
            .child(match picture {
                Some(i) => frame.child(img(i).size_full().object_fit(ObjectFit::Cover)),
                None => frame.child(kind),
            })
            .child(div().w_full().text_xs().truncate().child(name))
            .when(dir, |d| d.cursor_pointer())
            .on_click(cx.listener(move |this, click, _, cx| {
                if first(click) {
                    this.open_entry(ix, cx)
                }
            }))
            .into_any_element()
    }

    fn toolbar(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        div()
            .h(px(48.))
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(rgb(p.line))
            .child(
                div()
                    .w(px(320.))
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(p.line))
                    .child(self.search.clone()),
            )
            .child(
                button("list", "清單", !self.grid, p).on_click(cx.listener(|t, _, _, cx| {
                    t.grid = false;
                    cx.notify()
                })),
            )
            .child(
                button("grid", "縮圖", self.grid, p).on_click(cx.listener(|t, _, _, cx| {
                    t.grid = true;
                    cx.notify()
                })),
            )
            .child(
                button("dark", "深色／淺色", false, p)
                    .on_click(move |_, _, cx| choose(!p.dark, cx)),
            )
            .child(div().flex_1())
            .child(
                button("other", "選擇其他資料夾", false, p)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ChooseFolder))),
            )
    }

    fn path_line(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let here = match self.at.as_str() {
            "" => self.library.name.clone(),
            at => format!(
                "{} / {}",
                self.library.name,
                at.trim_end_matches('/').replace('/', " / ")
            ),
        };
        div()
            .h(px(32.))
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(rgb(p.line))
            .when(!self.at.is_empty(), |d| {
                d.child(
                    button("up", "上一層", false, p).on_click(cx.listener(|t, _, _, cx| {
                        let up = paths::parent_dir(&t.at);
                        t.go(up, cx)
                    })),
                )
            })
            .child(div().flex_1().min_w_0().truncate().child(here))
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(p.dim))
                    .child(self.status.clone()),
            )
    }

    fn node(&self, ix: usize, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let n = &self.tree[ix];
        div()
            .id(ix)
            .h(px(26.))
            .w_full()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .pl(px(8. + 14. * n.depth as f32))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(p.hover)))
            .when(self.at == n.path, |s| s.bg(rgb(p.on)))
            .child(if n.open { "▾" } else { "▸" })
            .child(div().min_w_0().truncate().child(n.name.clone()))
            .on_click(cx.listener(move |this, click, _, cx| {
                if first(click) {
                    this.pick(ix, cx)
                }
            }))
    }
}

const TREE: f32 = 240.;

impl Render for Browser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.fresh) {
            window.focus(&self.search.focus_handle(cx), cx);
        }
        self.thumbs.next_frame();
        self.thumbs.evict(window, cx);
        let p = palette(window, cx);
        let files = if self.grid {
            let width = window.viewport_size().width.as_f32() - TREE;
            let across = ((width / 165.) as usize).max(1);
            let rows = self.shown.len().div_ceil(across);
            let draw = move |this: &mut Self,
                             range: Range<usize>,
                             _: &mut Window,
                             cx: &mut Context<Self>| {
                let row = |r: usize| {
                    let cells = (r * across..(r + 1) * across).map(|ix| this.cell(ix, p, cx));
                    let row = div().h(px(170.)).w_full().flex().gap_2().px_2();
                    row.children(cells.collect::<Vec<_>>())
                };
                range.map(row).collect::<Vec<_>>()
            };
            uniform_list("grid", rows, cx.processor(draw))
                .track_scroll(&self.grid_scroll)
                .size_full()
        } else {
            let draw = move |this: &mut Self,
                             range: Range<usize>,
                             _: &mut Window,
                             cx: &mut Context<Self>| {
                range.map(|ix| this.row(ix, p, cx)).collect::<Vec<_>>()
            };
            uniform_list("rows", self.shown.len(), cx.processor(draw))
                .track_scroll(&self.list_scroll)
                .size_full()
        };
        let draw =
            move |this: &mut Self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>| {
                range.map(|ix| this.node(ix, p, cx)).collect::<Vec<_>>()
            };
        let tree = uniform_list("tree", self.tree.len(), cx.processor(draw)).size_full();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.toolbar(p, cx))
            .child(self.path_line(p, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .w(px(TREE))
                            .flex_none()
                            .h_full()
                            .bg(rgb(p.side))
                            .border_r_1()
                            .border_color(rgb(p.line))
                            .child(tree),
                    )
                    .child(div().flex_1().min_w_0().h_full().child(files)),
            )
    }
}
