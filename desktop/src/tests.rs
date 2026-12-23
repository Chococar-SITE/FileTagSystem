//! What can be tested without a screen.
use crate::{input::TextInput, shell::Shell};
use gpui::{AppContext, Focusable, TestAppContext, VisualTestContext};

#[gpui::test]
fn chinese_input_through_an_input_method(cx: &mut TestAppContext) {
    use gpui::{EntityInputHandler, Render, prelude::*};
    struct Page(gpui::Entity<TextInput>);
    impl Render for Page {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            gpui::div().size_full().child(self.0.clone())
        }
    }
    let (page, cx): (_, &mut VisualTestContext) = cx.add_window_view(|w, cx| {
        crate::input::bind(cx);
        let field = cx.new(|cx| TextInput::new("", cx));
        w.focus(&field.focus_handle(cx), cx);
        Page(field)
    });
    let field = page.read_with(cx, |p, _| p.0.clone());
    field.update_in(cx, |i, w, cx| {
        assert!(i.focus_handle(cx).is_focused(w));
        // ㄓㄨㄥ is being composed, then becomes 中
        i.replace_and_mark_text_in_range(None, "ㄓㄨㄥ", None, w, cx);
        assert!(i.marked());
        // The list of candidates needs a place also before the next frame.
        let field = gpui::Bounds::new(
            gpui::point(gpui::px(10.), gpui::px(20.)),
            gpui::size(gpui::px(300.), gpui::px(20.)),
        );
        assert!(i.bounds_for_range(0..0, field, w, cx).is_some());
        i.replace_text_in_range(None, "中文", w, cx);
        assert!(!i.marked());
        assert_eq!(i.text(), "中文");
    });
    cx.simulate_keystrokes("backspace");
    field.read_with(cx, |i, _| assert_eq!(i.text(), "中"));
}

/// The real thing in one go, as the private paths are set once per process:
/// server part, folder, window; pictures of it for those who want to look.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_is_shown_and_nothing_else() {
    use gpui::{HeadlessAppContext, px, size};
    use std::sync::{Arc, Mutex};
    let dir = std::env::temp_dir().join(format!("filetag-desktop-{}", std::process::id()));
    let root = dir.join("我的檔案");
    // As on a stick: the program lies in the folder that is looked at.
    let data = root.join("試用版/data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(root.join("照片/旅行")).unwrap();
    for i in 0..40 {
        let p = image::RgbImage::from_fn(640, 480, |x, y| {
            image::Rgb([(x / 3) as u8, (y / 2) as u8, (i * 6) as u8])
        });
        p.save(root.join(format!("照片/相片 {i:02}.jpg"))).unwrap();
    }
    // Both would lead to a PostgreSQL server that is not there.
    std::fs::write(data.join("database.json"), "{}").unwrap();
    // SAFETY: nothing else in this test program reads or writes it by now.
    unsafe { std::env::set_var("DATABASE_URL", "postgres://a:b@127.0.0.1:1/c") };

    let rt = tokio::runtime::Runtime::new().unwrap();
    let handle = rt.handle().clone();
    let open = Arc::new(Mutex::new(None));
    let text = Arc::new(gpui_renderer_wgpu::CosmicTextSystem::new(crate::look::FONT));
    let mut cx = HeadlessAppContext::with_platform(
        text,
        Arc::new(()),
        gpui_platform::current_headless_renderer,
    );
    let (d, o, r) = (data.clone(), open.clone(), root.clone());
    let window = cx
        .open_window(size(px(1100.), px(700.)), |w, cx| {
            cx.new(|cx| {
                let mut shell = Shell::new(d, handle, o, w, cx);
                shell.open(r, cx);
                shell
            })
        })
        .unwrap();
    type Check<'a> = &'a dyn Fn(&Shell, &gpui::App) -> bool;
    let wait = |cx: &mut HeadlessAppContext, done: Check| {
        for _ in 0..1000 {
            cx.run_until_parked();
            let look = |v: gpui::AnyView, _: &mut gpui::Window, cx: &mut gpui::App| {
                done(v.downcast::<Shell>().unwrap().read(cx), cx)
            };
            if cx.update_window(window.into(), look).unwrap() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("never");
    };
    let names = |s: &Shell, cx: &gpui::App| -> Vec<String> {
        let b = s.browser();
        b.map(|b| b.read(cx).names().iter().map(|n| n.to_string()).collect())
            .unwrap_or_default()
    };
    let shots = std::env::var_os("SHOTS").map(std::path::PathBuf::from);
    let shot = |cx: &mut HeadlessAppContext, name: &str| {
        cx.update_window(window.into(), |_, w, _| w.refresh())
            .unwrap();
        cx.run_until_parked();
        let picture = cx.capture_screenshot(window.into()).unwrap();
        if let Some(to) = &shots {
            picture.save(to.join(name)).unwrap();
        }
    };
    shot(&mut cx, "start.png");
    wait(&mut cx, &|s, cx| names(s, cx) == ["照片", "試用版"]);

    // Database, key, backups and thumbnails are nobody's business.
    let (client, site) = {
        let site = open.lock().unwrap().clone().unwrap();
        let shell = |v: gpui::AnyView, _: &mut gpui::Window, cx: &mut gpui::App| {
            v.downcast::<Shell>().unwrap().read(cx).client().unwrap()
        };
        (cx.update_window(window.into(), shell).unwrap(), site)
    };
    std::fs::create_dir_all(data.join("backups")).unwrap();
    std::fs::write(data.join("backups/filetag-1.db"), "x").unwrap();
    rt.block_on(async {
        let own = client.list(1, "試用版/").await.unwrap();
        assert!(own.entries.is_empty(), "{:?}", own.entries);
        assert!(data.join("filetag.db").exists() && data.join("master.key").exists());
        for p in [
            "",
            "filetag.db",
            "master.key",
            "lock",
            "backups/",
            "backups/filetag-1.db",
            "thumbnails/",
        ] {
            let p = format!("試用版/data/{p}");
            let url = |what: &str| format!("{what}path={}", filetag_shared::enc(&p));
            for url in [url("/api/files?storage_id=1&"), url("/api/storages/1/raw?")] {
                let got = client.get::<serde_json::Value>(&url).await.unwrap_err();
                assert!(got.to_string().starts_with("404"), "{url}: {got}");
            }
        }
        let st: Vec<filetag_shared::Storage> = client.get("/api/storages").await.unwrap();
        assert!(st.len() == 1 && st[0].scan.rescan_hours.is_none() && st[0].last_scan_at.is_none());
        // Chosen again: the same library.
        assert_eq!(client.library(&root).await.unwrap().id, 1);
    });

    let browser = |cx: &mut HeadlessAppContext,
                   f: &mut dyn FnMut(
        &mut crate::browser::Browser,
        &mut gpui::Window,
        &mut gpui::Context<crate::browser::Browser>,
    )| {
        cx.update_window(window.into(), |v, w, cx| {
            let b = v.downcast::<Shell>().unwrap().read(cx).browser().unwrap();
            b.update(cx, |b, cx| f(b, w, cx))
        })
        .unwrap()
    };
    browser(&mut cx, &mut |b, _, cx| b.go("照片/".into(), cx));
    wait(&mut cx, &|s, cx| names(s, cx).len() == 41);
    shot(&mut cx, "list.png");
    browser(&mut cx, &mut |b, _, cx| {
        b.grid = true;
        crate::look::choose(true, cx);
    });
    shot(&mut cx, "asked.png");
    wait(&mut cx, &|s, cx| {
        let counts = s.browser().unwrap().read(cx).thumbs.counts();
        counts.0 == 0 && counts.1 > 10
    });
    shot(&mut cx, "grid-dark.png");
    // Composing leaves the list alone; the finished word narrows it down.
    browser(&mut cx, &mut |b, w, cx| {
        use gpui::EntityInputHandler;
        b.search.update(cx, |i, cx| {
            i.replace_and_mark_text_in_range(None, "ㄌㄩˇ", None, w, cx)
        });
    });
    cx.run_until_parked();
    wait(&mut cx, &|s, cx| names(s, cx).len() == 41);
    browser(&mut cx, &mut |b, w, cx| {
        use gpui::EntityInputHandler;
        b.search
            .update(cx, |i, cx| i.replace_text_in_range(None, "旅", w, cx));
    });
    wait(&mut cx, &|s, cx| names(s, cx) == ["旅行"]);

    site.wind_down();
    rt.block_on(site.close());
    let wal = std::fs::metadata(data.join("filetag.db-wal"));
    assert!(wal.is_err() || wal.unwrap().len() == 0);
    std::fs::remove_dir_all(dir).ok();
}
