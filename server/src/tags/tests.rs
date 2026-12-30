use super::*;
use crate::db::{params, test_db, Connection};
use crate::error::Error;
use crate::search;
use crate::storage::FileInfo;
use filetag_shared::{FieldTypeInput, SearchFilter, SearchQuery};

fn ft(c: &Connection, name: &str, multi: bool) -> i64 {
    create_field_type(
        c,
        &FieldTypeInput {
            name: Some(name.into()),
            allow_multi: Some(multi),
            description: None,
        },
    )
    .unwrap()
    .id
}

fn dir(p: &str) -> FileInfo {
    FileInfo {
        path: p.into(),
        is_dir: p.is_empty() || p.ends_with('/'),
        size: 0,
        modified: None,
        real: None,
        via: Vec::new(),
    }
}

fn storage(c: &Connection) -> i64 {
    c.insert(
        "INSERT INTO storage_providers(name,type,root_path) VALUES ('s','local','/r')",
        [],
    )
    .unwrap()
}

/// [`search::search`] by somebody who may read everything.
fn find(
    c: &Connection,
    storage: Option<i64>,
    filters: &[SearchFilter],
    inherit: bool,
    limit: i64,
    cursor: i64,
) -> crate::error::Result<(Vec<search::Hit>, Option<i64>)> {
    let q = SearchQuery {
        storage_id: storage,
        limit: Some(limit),
        cursor: Some(cursor),
        ..by_tags(filters, inherit)
    };
    search::search(c, &q, &mut |_, _| true)
}

fn by_tags(filters: &[SearchFilter], inherit: bool) -> SearchQuery {
    SearchQuery {
        filters: filters.to_vec(),
        inherit,
        ..Default::default()
    }
}

#[test]
fn values_are_listed_in_natural_order() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let t = ft(c, "話數", false);
        for v in ["第10話", "第2話", "b", "A", "第1話"] {
            create_value(c, t, None, v)?;
        }
        let names: Vec<_> = value_tree(c, t, true)?
            .into_iter()
            .map(|n| n.value)
            .collect();
        assert_eq!(names, ["A", "b", "第1話", "第2話", "第10話"]);
        Ok(())
    })
    .unwrap();
}

/// 32 levels at most, whether by adding or by moving a branch below another;
/// a deeper tree from an earlier version can still be made flatter.
#[test]
fn trees_have_a_depth_limit() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let t = ft(c, "地點", false);
        let mut chain = vec![create_value(c, t, None, "1")?.id];
        for i in 2..=32 {
            chain.push(create_value(c, t, chain.last().copied(), &i.to_string())?.id);
        }
        let deepest = chain.last().copied();
        assert!(matches!(
            create_value(c, t, deepest, "33"),
            Err(Error::Invalid(_))
        ));
        // A branch of two levels fits below level 30, not below level 31.
        let top = create_value(c, t, None, "x")?.id;
        create_value(c, t, Some(top), "y")?;
        assert!(matches!(
            move_value(c, top, Some(chain[30])),
            Err(Error::Invalid(_))
        ));
        move_value(c, top, Some(chain[29]))?;

        c.execute(
            "INSERT INTO field_values(id,field_type_id,parent_id,value,path)
             SELECT 9000,field_type_id,id,'old',path||'9000/' FROM field_values WHERE id=?",
            [deepest],
        )?;
        move_value(c, chain[1], None)?;
        assert_eq!(get_value(c, 9000)?.path.matches('/').count() - 1, 32);
        Ok(())
    })
    .unwrap();
}

#[test]
fn tree_paths_move_and_cycle() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let t = ft(c, "引擎", false);
        let a = create_value(c, t, None, "引擎A")?;
        let v1 = create_value(c, t, Some(a.id), "版本1")?;
        let v11 = create_value(c, t, Some(v1.id), "1.1")?;
        assert_eq!(v11.path, format!("/{}/{}/{}/", a.id, v1.id, v11.id));
        let b = create_value(c, t, None, "引擎B")?;
        // same label under a different parent is fine; same parent is not
        create_value(c, t, Some(b.id), "版本1")?;
        assert!(matches!(
            create_value(c, t, Some(a.id), "版本1"),
            Err(Error::Conflict(_))
        ));
        assert!(matches!(
            create_value(c, t, Some(a.id), "  "),
            Err(Error::Invalid(_))
        ));
        // cycle
        assert!(matches!(
            move_value(c, a.id, Some(v11.id)),
            Err(Error::Invalid(_))
        ));
        // move v1 under b conflicts (b already has 版本1)
        assert!(matches!(
            move_value(c, v1.id, Some(b.id)),
            Err(Error::Conflict(_))
        ));
        rename_value(c, v1.id, "版本X")?;
        move_value(c, v1.id, Some(b.id))?;
        assert_eq!(
            get_value(c, v11.id)?.path,
            format!("/{}/{}/{}/", b.id, v1.id, v11.id)
        );
        // other field type parent refused
        let other = ft(c, "其他", false);
        let o = create_value(c, other, None, "o")?;
        assert!(matches!(
            move_value(c, v1.id, Some(o.id)),
            Err(Error::Invalid(_))
        ));
        Ok(())
    })
    .unwrap();
}

#[test]
fn prefix_slash_guard_1_vs_10() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let t = ft(c, "t", false);
        // create ids 1..=10 at root so that /1/ and /10/ both exist
        let mut ids = Vec::new();
        for i in 0..10 {
            ids.push(create_value(c, t, None, &format!("v{i}"))?.id);
        }
        let first = ids[0];
        let tenth = *ids
            .iter()
            .find(|i| i.to_string().starts_with(&first.to_string()) && **i != first)
            .unwrap();
        let _child = create_value(c, t, Some(tenth), "child-of-10")?;
        let d = value_influence(c, first)?;
        assert_eq!(d.values, 1, "deleting /{first}/ must not include /{tenth}/");
        let expanded = search::expand(
            c,
            &SearchFilter {
                field_type_id: t,
                field_value_id: first,
                strict: false,
            },
        )?;
        assert_eq!(expanded, vec![first]);
        Ok(())
    })
    .unwrap();
}

#[test]
fn apply_validates_type_and_single_value() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let sid = storage(c);
        let work = ft(c, "作品", false);
        let chara = ft(c, "角色", true);
        let ark = create_value(c, work, None, "明日方舟")?;
        let aot = create_value(c, work, None, "進擊的巨人")?;
        let kal = create_value(c, chara, None, "凱爾希")?;
        let ami = create_value(c, chara, None, "阿米婭")?;
        let fid = apply_by_path(c, sid, &dir("X/"), Some(work), ark.id)?;
        // a value applied under the wrong field type is refused
        assert!(matches!(
            apply(c, fid, Some(chara), ark.id),
            Err(Error::Invalid(_))
        ));
        // single-value replaces
        apply(c, fid, Some(work), aot.id)?;
        let eff = effective_fields(c, sid, "X/")?;
        assert_eq!(eff.iter().filter(|e| e.field_type_id == work).count(), 1);
        // multi-value keeps both and both are reported (Go version dropped all but one)
        apply(c, fid, Some(chara), kal.id)?;
        apply(c, fid, None, ami.id)?;
        let eff = effective_fields(c, sid, "X/")?;
        let names: Vec<_> = eff
            .iter()
            .filter(|e| e.field_type_id == chara)
            .map(|e| e.value.as_str())
            .collect();
        assert_eq!(names.len(), 2);
        // remove a single value
        remove_value(c, fid, chara, kal.id)?;
        assert_eq!(
            effective_fields(c, sid, "X/")?
                .iter()
                .filter(|e| e.field_type_id == chara)
                .count(),
            1
        );
        // the DB trigger is a safety net for single-value fields
        let raw = c.execute(
            "INSERT INTO file_fields(file_id, field_type_id, field_value_id) VALUES (?,?,?)",
            crate::db::params![fid, work, ark.id],
        );
        assert!(raw.is_err());
        // turning multi off is refused while an item has two values
        apply(c, fid, None, kal.id)?;
        let r = update_field_type(
            c,
            chara,
            &FieldTypeInput {
                allow_multi: Some(false),
                ..Default::default()
            },
        );
        assert!(matches!(r, Err(Error::Conflict(_))));
        // renaming alone does not touch allow_multi
        let renamed = update_field_type(
            c,
            chara,
            &FieldTypeInput {
                name: Some("人物".into()),
                ..Default::default()
            },
        )?;
        assert!(renamed.allow_multi);
        Ok(())
    })
    .unwrap();
}

/// Known and new items, some named twice, in two storages.
#[test]
fn a_batch_does_the_same_to_every_item() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let (s1, s2) = (storage(c), storage(c));
        let (one, many, old) = (ft(c, "one", false), ft(c, "many", true), ft(c, "old", true));
        let value = |t, name| create_value(c, t, None, name).map(|v| v.id);
        let (a, b) = (value(one, "a")?, value(one, "b")?);
        let (x, y, z) = (value(many, "x")?, value(many, "y")?, value(many, "z")?);
        let o = value(old, "o")?;
        let known = apply_by_path(c, s1, &dir("known/"), None, a)?;
        for v in [x, y, o] {
            apply(c, known, None, v)?;
        }
        let ops: Vec<BatchOp> = [(s2, "new"), (s1, "known/"), (s1, "new"), (s1, "known/")]
            .map(|(storage_id, p)| BatchOp {
                storage_id,
                fi: dir(p),
            })
            .into();
        let set = |field_type_id, field_value_id| filetag_shared::FieldRef {
            field_type_id,
            field_value_id,
        };
        // Of a single-value field, the last one counts.
        let add = [set(one, a), set(many, z), set(one, b)];
        let ids = batch(c, &ops, &add, &[old], &[set(many, y)])?;
        assert_eq!(ids.len(), 4);
        for (sid, path, want) in [
            (s1, "known/", vec![b, x, z]),
            (s1, "new", vec![b, z]),
            (s2, "new", vec![b, z]),
        ] {
            let mut got: Vec<i64> = effective_fields(c, sid, path)?
                .iter()
                .map(|f| f.value_id)
                .collect();
            got.sort_unstable();
            assert_eq!(got, want, "{path}");
        }
        let wrong = batch(c, &ops, &[set(one, x)], &[], &[]);
        assert!(matches!(wrong, Err(Error::Invalid(_))));
        Ok(())
    })
    .unwrap();
}

#[test]
fn inheritance_nearest_wins_and_batch_listing() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let sid = storage(c);
        let work = ft(c, "作品", false);
        let scene = ft(c, "場景", false);
        let game = create_value(c, work, None, "手機遊戲")?;
        let ark = create_value(c, work, Some(game.id), "明日方舟")?;
        let other = create_value(c, work, None, "其他")?;
        let rhodes = create_value(c, scene, None, "羅德島")?;
        apply_by_path(c, sid, &dir("P/"), None, ark.id)?;
        apply_by_path(c, sid, &dir("P/sub/"), None, other.id)?;
        apply_by_path(c, sid, &dir("P/sub/deep/"), None, rhodes.id)?;

        let eff = effective_fields(c, sid, "P/sub/deep/file.png")?;
        let w = eff.iter().find(|e| e.field_type_id == work).unwrap();
        assert_eq!(w.value, "其他", "nearest ancestor wins");
        assert!(w.inherited);
        assert_eq!(w.source_path, "P/sub/");
        let s = eff.iter().find(|e| e.field_type_id == scene).unwrap();
        assert_eq!(s.source_path, "P/sub/deep/");

        let own = effective_fields(c, sid, "P/")?;
        assert_eq!(own[0].breadcrumb, vec!["手機遊戲", "明日方舟"]);
        assert!(!own[0].inherited);

        let batch = effective_chips_batch(c, sid, &["P/a.txt", "P/sub/", "Q/"])?;
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0][0].value, "明日方舟");
        assert!(batch[0][0].inherited);
        assert_eq!(batch[1][0].value, "其他");
        assert!(!batch[1][0].inherited);
        assert!(batch[2].is_empty());
        Ok(())
    })
    .unwrap();
}

/// A tag on the storage's root (`""`) is one on a folder like any other.
#[test]
fn the_root_folder_hands_down_its_tags() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let sid = storage(c);
        let work = ft(c, "作品", false);
        let ark = create_value(c, work, None, "明日方舟")?;
        let other = create_value(c, work, None, "其他")?;
        let root = apply_by_path(c, sid, &dir(""), None, ark.id)?;
        let below = apply_by_path(c, sid, &dir("作品/"), None, other.id)?;
        let file = catalog_row(c, sid, "\u{10fffd}.txt");
        let from = |path: &str| {
            let e = effective_fields(c, sid, path).unwrap().remove(0);
            (e.value_id, e.source_path)
        };
        assert_eq!(from(""), (ark.id, "".into()));
        assert_eq!(from("a/b.txt"), (ark.id, "".into()));
        assert_eq!(from("作品/b.txt"), (other.id, "作品/".into()));
        for (value, want) in [(ark.id, vec![root, file]), (other.id, vec![below])] {
            let f = filetag_shared::SearchFilter {
                field_type_id: work,
                field_value_id: value,
                strict: false,
            };
            let (hits, _) = find(c, None, &[f], true, 10, 0)?;
            assert_eq!(hits.iter().map(|h| h.id).collect::<Vec<_>>(), want);
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn governance_merge_usage_unused_tree() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let sid = storage(c);
        let chara = ft(c, "角色", true);
        let a = create_value(c, chara, None, "Kal'tsit")?;
        let b = create_value(c, chara, None, "凱爾希")?;
        let unused = create_value(c, chara, None, "沒人用")?;
        add_alias(c, a.id, "kaltsit")?;
        assert!(matches!(
            add_alias(c, a.id, "KALTSIT"),
            Err(Error::Conflict(_))
        ));
        apply_by_path(c, sid, &dir("1/"), None, a.id)?;
        apply_by_path(c, sid, &dir("2/"), None, a.id)?;
        apply_by_path(c, sid, &dir("2/"), None, b.id)?;
        merge_value(c, a.id, b.id)?;
        assert_eq!(value_usage(c, b.id)?.direct, 2, "deduped on 2/");
        let aliases: Vec<_> = list_aliases(c, b.id)?
            .into_iter()
            .map(|x| x.alias)
            .collect();
        assert!(
            aliases.contains(&"Kal'tsit".to_string()) && aliases.contains(&"kaltsit".to_string())
        );
        let un = unused_values(c, chara)?;
        assert_eq!(un.iter().map(|v| v.id).collect::<Vec<_>>(), vec![unused.id]);
        let tree = value_tree(c, chara, true)?;
        let nb = tree.iter().find(|n| n.id == b.id).unwrap();
        assert_eq!((nb.direct, nb.subtree), (Some(2), Some(2)));
        // merged label is searchable as an alias
        let hits = search::search_values(c, "Kal", None, 10)?;
        assert_eq!(hits[0].value.id, b.id);
        assert_eq!(hits[0].field_type_name, "角色");
        Ok(())
    })
    .unwrap();
}

#[test]
fn search_modes_and_facets() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let sid = storage(c);
        let work = ft(c, "作品", false);
        let chara = ft(c, "角色", true);
        let game = create_value(c, work, None, "手機遊戲")?;
        let ark = create_value(c, work, Some(game.id), "明日方舟")?;
        let anime = create_value(c, work, None, "動畫")?;
        let aot = create_value(c, work, Some(anime.id), "進擊的巨人")?;
        let kal = create_value(c, chara, None, "凱爾希")?;
        let eren = create_value(c, chara, None, "艾連")?;
        let a = apply_by_path(c, sid, &dir("Ark/"), None, ark.id)?;
        apply(c, a, None, kal.id)?;
        let b = apply_by_path(c, sid, &dir("AoT/"), None, aot.id)?;
        apply(c, b, None, eren.id)?;
        // indexed children (as a scan would create)
        catalog_row(c, sid, "Ark/fan/");
        catalog_row(c, sid, "Ark/fan/x.png");
        let over = catalog_row(c, sid, "Ark/other/");
        apply(c, over, None, aot.id)?;

        let f = |ftid, vid, strict| SearchFilter {
            field_type_id: ftid,
            field_value_id: vid,
            strict,
        };
        // fuzzy: 手機遊戲 includes 明日方舟
        let (h, _) = find(c, None, &[f(work, game.id, false)], false, 50, 0)?;
        assert_eq!(
            h.iter().map(|x| x.path.as_str()).collect::<Vec<_>>(),
            vec!["Ark/"]
        );
        // strict: only exactly 手機遊戲 → none
        assert!(find(c, None, &[f(work, game.id, true)], false, 50, 0)?
            .0
            .is_empty());
        // AND across facets
        let (h, _) = find(
            c,
            None,
            &[f(work, game.id, false), f(chara, kal.id, false)],
            false,
            50,
            0,
        )?;
        assert_eq!(h.len(), 1);
        assert!(find(
            c,
            None,
            &[f(work, game.id, false), f(chara, eren.id, false)],
            false,
            50,
            0
        )?
        .0
        .is_empty());
        // a value id from another field never matches
        assert!(find(c, None, &[f(chara, ark.id, false)], false, 50, 0)?
            .0
            .is_empty());
        // inherit: children of Ark/ match, but Ark/other/ overrides 作品 → excluded
        let (h, _) = find(c, None, &[f(work, ark.id, false)], true, 50, 0)?;
        let paths: Vec<_> = h.iter().map(|x| x.path.as_str()).collect();
        assert_eq!(paths, vec!["Ark/", "Ark/fan/", "Ark/fan/x.png"]);
        assert_eq!(h[2].via.as_deref(), Some("Ark/"));
        // pagination
        let (p1, next) = find(c, None, &[f(work, ark.id, false)], true, 1, 0)?;
        assert_eq!(p1.len(), 1);
        let (p2, _) = find(c, None, &[f(work, ark.id, false)], true, 5, next.unwrap())?;
        assert_eq!(p2.len(), 2);

        // facets: everything tagged; 動畫 rolls up 進擊的巨人 (AoT/ + Ark/other/)
        let fs = search::facets(c, &by_tags(&[], false), 50, &mut |_, _| true)?;
        let works = fs.fields.iter().find(|x| x.field_type_id == work).unwrap();
        let count = |label: &str| {
            works
                .values
                .iter()
                .find(|v| v.value == label)
                .map(|v| v.count)
        };
        assert_eq!(count("動畫"), Some(2));
        assert_eq!(count("手機遊戲"), Some(1));
        // narrowed by a filter
        let fs = search::facets(
            c,
            &by_tags(&[f(chara, kal.id, false)], false),
            50,
            &mut |_, _| true,
        )?;
        let works = fs.fields.iter().find(|x| x.field_type_id == work).unwrap();
        assert_eq!(works.values.len(), 2); // 手機遊戲 + 明日方舟

        // Inherit-mode facets count EFFECTIVE tags. Tag Ark/fan/ with 艾連: it
        // overrides 角色 for fan/ and fan/x.png, and Ark/other/ drops out
        // because it overrides 作品.
        let fan = catalog_row(c, sid, "Ark/fan/");
        apply(c, fan, None, eren.id)?;
        let direct = search::facets(
            c,
            &by_tags(&[f(work, ark.id, false)], false),
            50,
            &mut |_, _| true,
        )?;
        let direct_chars = direct
            .fields
            .iter()
            .find(|x| x.field_type_id == chara)
            .unwrap();
        assert!(direct_chars.values.iter().all(|v| v.value != "艾連"));
        let inh = search::facets(
            c,
            &by_tags(&[f(work, ark.id, false)], true),
            50,
            &mut |_, _| true,
        )?;
        let chars = inh
            .fields
            .iter()
            .find(|x| x.field_type_id == chara)
            .unwrap();
        let n = |label: &str| {
            chars
                .values
                .iter()
                .find(|v| v.value == label)
                .map(|v| v.count)
        };
        assert_eq!(n("艾連"), Some(2)); // fan/ + fan/x.png
        assert_eq!(n("凱爾希"), Some(1)); // Ark/ only
        Ok(())
    })
    .unwrap();
}

fn catalog_row(c: &Connection, sid: i64, path: &str) -> i64 {
    crate::catalog::materialize(c, sid, &dir(path)).unwrap()
}

#[test]
fn value_search_short_long_and_injection_safe() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let t = ft(c, "作品", false);
        let g = create_value(c, t, None, "手機遊戲")?;
        create_value(c, t, Some(g.id), "明日方舟")?;
        create_value(c, t, None, "100%_done")?;
        assert_eq!(search::search_values(c, "方舟", None, 10)?.len(), 1); // 2 chars → LIKE
        let hits = search::search_values(c, "明日方", None, 10)?; // FTS
        assert_eq!(hits[0].breadcrumb, vec!["手機遊戲", "明日方舟"]);
        assert_eq!(search::search_values(c, "%", None, 10)?.len(), 1); // literal %
        assert_eq!(search::search_values(c, "\" OR \"", None, 10)?.len(), 0);
        assert!(search::search_values(c, "  ", None, 10)?.is_empty());
        Ok(())
    })
    .unwrap();
}

/// The items below each tag are looked up once. Checking them one by one
/// against every folder with the other tag took minutes for this library.
#[test]
fn inherit_search_by_two_tags_does_not_multiply() {
    let (_d, db) = test_db();
    db.write_tx_sync(|c| {
        let sid = storage(c);
        let (work, chara) = (ft(c, "作品", false), ft(c, "角色", true));
        let ark = create_value(c, work, None, "明日方舟")?;
        let amiya = create_value(c, chara, None, "阿米婭")?;
        let scene = ft(c, "場景", false);
        let sea = create_value(c, scene, None, "海邊")?;
        let mut st = c.prepare("INSERT INTO files(storage_id, path, is_dir) VALUES (?,?,?)")?;
        for d in 0..200 {
            st.execute(params![sid, format!("A{d}/"), true])?;
            for f in 0..100 {
                st.execute(params![sid, format!("A{d}/{f}.png"), false])?;
                st.execute(params![sid, format!("B{d}/{f}.png"), false])?;
            }
        }
        let tag = "INSERT INTO file_fields(file_id, field_type_id, field_value_id)
                   SELECT id, ?, ? FROM files WHERE path LIKE ?";
        c.execute(tag, params![work, ark.id, "A%/"])?;
        c.execute(tag, params![chara, amiya.id, "B%.png"])?;
        apply_by_path(c, sid, &dir("A7/7.png"), None, amiya.id)?;
        let filters = [(work, ark.id), (chara, amiya.id)].map(|(t, v)| SearchFilter {
            field_type_id: t,
            field_value_id: v,
            strict: false,
        });
        let start = std::time::Instant::now();
        let (hits, _) = find(c, None, &filters, true, 50, 0)?;
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "A7/7.png");

        // Many match, but none of the first 20,000 files. PostgreSQL chose badly
        // when it knew the numbers, too.
        let tag = "INSERT INTO file_fields(file_id, field_type_id, field_value_id)
                   SELECT id, ?, ? FROM files WHERE path LIKE ?";
        c.execute(tag, params![scene, sea.id, "A1__/"])?;
        c.execute_batch("ANALYZE")?;
        let filters = [(work, ark.id), (scene, sea.id)].map(|(t, v)| SearchFilter {
            field_type_id: t,
            field_value_id: v,
            strict: false,
        });
        let start = std::time::Instant::now();
        let (hits, _) = find(c, None, &filters, true, 50, 0)?;
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
        assert_eq!((hits.len(), hits[0].path.as_str()), (50, "A100/"));
        Ok(())
    })
    .unwrap();
}

#[test]
fn inherit_search_scales_with_matches_not_library_size() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let sid = storage(c);
        let t = ft(c, "作品", false);
        let v = create_value(c, t, None, "X")?;
        let tx = c.transaction()?;
        {
            let mut st = tx.prepare("INSERT INTO files(storage_id, path, is_dir) VALUES (?,?,?)")?;
            for i in 0..30_000 {
                // 29 noisy folders, one tagged folder "Tagged/" with 1000 items;
                // "Tagged-x/" and "Tagged0/" sort right next to the range bounds.
                let (dir, name) = match i % 30 {
                    0 => ("Tagged/".to_string(), format!("f{i}.png")),
                    1 => ("Tagged-x/".to_string(), format!("f{i}.png")),
                    2 => ("Tagged0/".to_string(), format!("f{i}.png")),
                    n => (format!("D{n}/"), format!("f{i}.png")),
                };
                st.execute(crate::db::params![sid, format!("{dir}{name}"), false])?;
            }
            for d in ["Tagged/", "Tagged-x/", "Tagged0/"] {
                st.execute(crate::db::params![sid, d, true])?;
            }
        }
        tx.commit()?;
        let dir: i64 = c.query_row("SELECT id FROM files WHERE path='Tagged/'", [], |r| r.get(0))?;
        apply(c, dir, None, v.id)?;
        let f = [SearchFilter { field_type_id: t, field_value_id: v.id, strict: false }];
        let start = std::time::Instant::now();
        let mut n = 0;
        let mut cursor = 0;
        loop {
            let (hits, next) = find(c, None, &f, true, 500, cursor)?;
            assert!(hits.iter().all(|h| h.path.starts_with("Tagged/")), "range must not leak into siblings");
            n += hits.len();
            match next {
                Some(x) => cursor = x,
                None => break,
            }
        }
        assert_eq!(n, 1001); // the folder + its 1000 items
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(5), "inherit search took {took:?}");
        if c.is_postgres() {
            return Ok(());
        }
        // The descendant range is answered from the (storage_id, path) index.
        let plan: Vec<String> = c
            .prepare(
                "EXPLAIN QUERY PLAN SELECT t.id FROM files a JOIN files t
                 ON t.storage_id = a.storage_id AND t.path >= a.path AND t.path < a.path || '0' WHERE a.id = 1",
            )?
            .query_map([], |r| r.get::<_, String>(3))?
            .collect::<rusqlite::Result<_>>()?;
        assert!(plan.iter().any(|p| p.contains("INDEX") && p.contains("path>")), "plan: {plan:?}");
        Ok(())
    })
    .unwrap();
}

/// The index has a value and its aliases as one text, a space between them.
/// What is looked for is in one of them, not the end of one and the start of
/// the next.
#[test]
fn value_search_does_not_match_across_names() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let t = ft(c, "作品", false);
        let foo = create_value(c, t, None, "foo")?;
        add_alias(c, foo.id, "bar")?;
        add_alias(c, foo.id, "qux quux")?;
        let other = create_value(c, t, None, "taboo bark")?;
        let found = |word: &str| -> crate::error::Result<Vec<i64>> {
            let hits = search::search_values(c, word, None, 10)?;
            Ok(hits.iter().map(|h| h.value.id).collect())
        };
        for word in ["o b", "oo ba", "r q", "bar qux", "foo bar"] {
            assert!(!found(word)?.contains(&foo.id), "{word}");
        }
        assert_eq!(found("oo ba")?, [other.id]);
        // In one name, a space is a character like any other.
        for word in ["ux qu", "UX QU", "qux quux"] {
            assert_eq!(found(word)?, [foo.id], "{word}");
        }
        Ok(())
    })
    .unwrap();
}

/// Among more partial matches than fit, the value called just that, by its
/// name or an alias, is the first.
#[test]
fn exact_aliases_come_before_partial_matches() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let t = ft(c, "作品", false);
        let genshin = create_value(c, t, None, "Genshin Impact (原神)")?;
        add_alias(c, genshin.id, "GI")?;
        add_alias(c, genshin.id, "原神GI")?;
        for i in 0..12 {
            create_value(c, t, None, &format!("gi{i}"))?;
            create_value(c, t, None, &format!("原神gi{i}"))?;
        }
        // Two characters are looked for without the index, three with it.
        for word in ["gi", "原神gi"] {
            let hits = search::search_values(c, word, None, 10)?;
            assert_eq!(hits.len(), 10);
            assert_eq!(hits[0].value.id, genshin.id, "{word}");
        }
        let named = create_value(c, t, None, "Gi")?;
        let hits = search::search_values(c, "gi", None, 10)?;
        assert_eq!(hits[0].value.id, named.id, "the name before the alias");
        assert_eq!(hits[1].value.id, genshin.id);
        Ok(())
    })
    .unwrap();
}

#[test]
fn facets_say_how_many_values_they_leave_out() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let sid = storage(c);
        let t = ft(c, "角色", true);
        let all = create_value(c, t, None, "全部")?;
        for i in 0..5 {
            let v = create_value(c, t, Some(all.id), &format!("v{i}"))?;
            apply_by_path(c, sid, &dir(&format!("{i}/")), None, v.id)?;
        }
        let f = [SearchFilter {
            field_type_id: t,
            field_value_id: all.id,
            strict: false,
        }];
        for (filters, inherit) in [(&f[..0], false), (&f, false), (&f, true)] {
            for (most, want) in [(4, (4, 2)), (6, (6, 0))] {
                let fs = search::facets(c, &by_tags(filters, inherit), most, &mut |_, _| true)?;
                let f = &fs.fields[0];
                assert_eq!(
                    (f.values.len(), f.more, fs.only_first),
                    (want.0, want.1, None)
                );
            }
        }
        Ok(())
    })
    .unwrap();
}

/// With *inherit* they are counted for the first 5000 items, and say so if
/// there are more — of those that one may see.
#[test]
fn facets_say_that_they_looked_at_some_only() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let sid = storage(c);
        let t = ft(c, "類型", false);
        let v = create_value(c, t, None, "a")?;
        apply_by_path(c, sid, &dir("G/"), None, v.id)?;
        c.execute_many(
            &format!("INSERT INTO files(storage_id, path, is_dir) VALUES ({sid}, ?, FALSE)"),
            (1..=5001).map(|i| [format!("G/{i}")]),
        )?;
        let f = [SearchFilter {
            field_type_id: t,
            field_value_id: v.id,
            strict: false,
        }];
        for (hidden, want) in [
            (0, (5000, Some(5000))),
            (1, (5000, Some(5000))),
            (2, (5000, None)),
        ] {
            let mut see = |_, p: &str| !(1..=hidden).any(|i| p == format!("G/{i}"));
            let fs = search::facets(c, &by_tags(&f, true), 30, &mut see)?;
            assert_eq!((fs.fields[0].values[0].count, fs.only_first), want);
        }
        Ok(())
    })
    .unwrap();
}

/// A tag on the storage itself counts for all that is in it, whatever it is
/// called.
#[test]
fn a_tag_on_the_storage_reaches_every_name() {
    let (_d, db) = test_db();
    db.write_sync(|c| {
        let sid = storage(c);
        let t = ft(c, "t", false);
        let v = create_value(c, t, None, "v")?;
        let paths = [
            "",
            "a",
            "漫/",
            "漫/a",
            "\u{10ffff}",
            "\u{10ffff}\u{10ffff}/",
        ];
        let below = format!("{}a", "\u{10ffff}\u{10ffff}/".repeat(4));
        for path in paths.into_iter().chain([&*below]) {
            let is_dir = path.is_empty() || path.ends_with('/');
            c.execute(
                "INSERT INTO files(storage_id, path, is_dir) VALUES (?,?,?)",
                params![sid, path, is_dir],
            )?;
        }
        let root: i64 = c.query_row("SELECT id FROM files WHERE path=''", [], |r| r.get(0))?;
        apply(c, root, None, v.id)?;
        let f = [SearchFilter {
            field_type_id: t,
            field_value_id: v.id,
            strict: false,
        }];
        let (hits, _) = find(c, None, &f, true, 50, 0)?;
        let mut found: Vec<&str> = hits.iter().map(|h| &*h.path).collect();
        found.sort_unstable();
        assert_eq!(found, [&paths[..], &[&*below]].concat());
        Ok(())
    })
    .unwrap();
}

/// Searches and facets in small random libraries give what going through every
/// item by the rules in §4.2 gives.
#[test]
fn random_searches_agree_with_a_simple_model() {
    use rand::seq::{IndexedRandom, IteratorRandom};
    use rand::{RngExt, SeedableRng};
    use std::collections::{BTreeMap, BTreeSet};

    struct Item {
        id: i64,
        storage: i64,
        path: String,
        tags: BTreeSet<(i64, i64)>, // (field, value)
    }
    // The tags that count for `item`, each with the path it comes from.
    fn effective<'a>(items: &'a [Item], item: &Item) -> BTreeMap<i64, (&'a str, Vec<i64>)> {
        let mut out: BTreeMap<i64, (&str, Vec<i64>)> = BTreeMap::new();
        for a in items.iter().filter(|a| a.storage == item.storage) {
            let folder = a.path.is_empty() || a.path.ends_with('/');
            if a.path != item.path && !(folder && item.path.starts_with(&a.path)) {
                continue;
            }
            for (field, value) in &a.tags {
                let (from, values) = out.entry(*field).or_insert((&a.path, Vec::new()));
                if a.path.len() > from.len() {
                    (*from, *values) = (&a.path, Vec::new());
                }
                if a.path.len() == from.len() {
                    values.push(*value);
                }
            }
        }
        out
    }

    let (_d, db) = test_db();
    for seed in 0..8 {
        let rng = &mut rand::rngs::StdRng::seed_from_u64(seed);
        db.write_tx_sync(|c| {
            for t in ["storage_providers", "field_types"] {
                c.execute(&format!("DELETE FROM {t}"), [])?;
            }
            let fields: Vec<i64> = (0..3).map(|i| ft(c, &format!("f{i}"), i > 0)).collect();
            let mut values: Vec<(i64, i64, Vec<i64>)> = Vec::new(); // field, id, itself and above
            for i in 0..12 {
                let field = *fields.choose(rng).unwrap();
                let above = values.iter().filter(|v| v.0 == field).choose(rng);
                let above = above.filter(|_| i % 3 > 0).cloned();
                let parent = above.as_ref().map(|v| v.1);
                let id = create_value(c, field, parent, &format!("v{i}"))?.id;
                let mut line = above.map_or(Vec::new(), |v| v.2);
                line.push(id);
                values.push((field, id, line));
            }

            // Names around the end of the range that stands for a folder, and of
            // all there are: the last character is one that a name can have.
            let names = ["A", "A-", "A0", "A_", "a", "漫", "é%", "É A", "\u{10ffff}"];
            let mut items: Vec<Item> = Vec::new();
            let storages = [storage(c), storage(c)];
            for sid in storages {
                let mut paths = BTreeSet::from([String::new()]);
                for _ in 0..60 {
                    let folders = paths.iter().filter(|p| p.is_empty() || p.ends_with('/'));
                    let (at, name) = (folders.choose(rng).unwrap(), names.choose(rng).unwrap());
                    let end = ["/", "/", ".png", ""].choose(rng).unwrap();
                    let path = format!("{at}{name}{end}");
                    paths.insert(path);
                }
                let mut paths: Vec<String> = paths.into_iter().collect();
                rand::seq::SliceRandom::shuffle(&mut paths[..], rng);
                for path in paths {
                    let sql = "INSERT INTO files(storage_id, path, is_dir) VALUES (?,?,?)";
                    let is_dir = path.is_empty() || path.ends_with('/');
                    let id = c.insert(sql, params![sid, path, is_dir])?;
                    let mut tags = BTreeSet::new();
                    for _ in 0..[0, 0, 1, 3, 6].choose(rng).copied().unwrap() {
                        let (field, value, _) = values.choose(rng).unwrap();
                        apply(c, id, None, *value)?;
                        if *field == fields[0] {
                            tags.retain(|(f, _)| f != field);
                        }
                        tags.insert((*field, *value));
                    }
                    items.push(Item {
                        id,
                        storage: sid,
                        path,
                        tags,
                    });
                }
            }

            for _ in 0..25 {
                let words = ["", "", "a", "_", "% É", "漫", "-", "A é", "0/"];
                let name = *words.choose(rng).unwrap();
                let n = rng.random_range(i64::from(name.is_empty())..4) as usize;
                let filters: Vec<SearchFilter> = values
                    .sample(rng, n)
                    .map(|(field, value, _)| SearchFilter {
                        field_type_id: *field,
                        field_value_id: *value,
                        strict: rng.random_bool(0.3),
                    })
                    .collect();
                let inherit = rng.random_bool(0.6);
                let scope = storages
                    .choose(rng)
                    .copied()
                    .filter(|_| rng.random_bool(0.3));
                let denied = items.choose(rng).unwrap();
                let hidden = rng
                    .random_bool(0.5)
                    .then_some((denied.storage, &denied.path));
                let visible = |sid: i64, path: &str| {
                    hidden.is_none_or(|(s, p)| s != sid || !path.starts_with(p.as_str()))
                };
                let what =
                    format!("seed {seed}: {filters:?} {name} {inherit} {scope:?} {hidden:?}");

                let matches = |f: &SearchFilter, value: &i64| {
                    let (_, id, line) = values.iter().find(|v| v.1 == *value).unwrap();
                    *id == f.field_value_id || (!f.strict && line.contains(&f.field_value_id))
                };
                let named = |path: &str| {
                    let last = path.trim_end_matches('/').rsplit('/').next().unwrap();
                    let mut words = name.split(' ');
                    words.all(|w| last.to_lowercase().contains(&w.to_lowercase()))
                };
                let mut want: Vec<(i64, Option<&str>)> = Vec::new();
                let mut counts: BTreeMap<i64, i64> = BTreeMap::new();
                for item in &items {
                    if scope.is_some_and(|s| s != item.storage)
                        || !visible(item.storage, &item.path)
                        || !named(&item.path)
                    {
                        continue;
                    }
                    let mut tags = effective(&items, item);
                    if !inherit {
                        tags.retain(|_, (from, _)| *from == item.path);
                    }
                    let source = |f: &SearchFilter| {
                        let (from, values) = tags.get(&f.field_type_id)?;
                        values.iter().any(|v| matches(f, v)).then_some(*from)
                    };
                    let Some(from) = filters.iter().map(source).collect::<Option<Vec<_>>>() else {
                        continue;
                    };
                    let via = from.into_iter().filter(|p| *p != item.path);
                    want.push((item.id, via.max_by_key(|p| p.len())));
                    let on = tags.values().flat_map(|(_, values)| values);
                    let on = on.map(|v| &values.iter().find(|x| x.1 == *v).unwrap().2);
                    for value in on.flatten().collect::<BTreeSet<_>>() {
                        *counts.entry(*value).or_default() += 1;
                    }
                }
                want.sort();

                let limit = rng.random_range(1..20);
                let mut q = SearchQuery {
                    storage_id: scope,
                    name: name.into(),
                    limit: Some(limit),
                    ..by_tags(&filters, inherit)
                };
                let mut got = Vec::new();
                loop {
                    let mut may = |s: i64, p: &str| visible(s, p);
                    let (hits, next) = search::search(c, &q, &mut may)?;
                    // Pages are full, and more is only promised if there is more.
                    let full = hits.len() == limit as usize;
                    let last = next.is_none() && hits.len() < limit as usize;
                    assert!(full || last, "{what}");
                    assert!(q.cursor.is_none() || !hits.is_empty(), "{what}");
                    q.cursor = next;
                    got.extend(hits.into_iter().map(|h| (h.id, h.via)));
                    if next.is_none() {
                        break;
                    }
                }
                let got: Vec<_> = got.iter().map(|(id, v)| (*id, v.as_deref())).collect();
                assert_eq!(got, want, "{what}");

                let mut may = |s: i64, p: &str| visible(s, p);
                let facets = search::facets(c, &q, 99, &mut may)?;
                let got = facets.fields.iter().flat_map(|f| &f.values);
                let got: BTreeMap<i64, i64> = got.map(|v| (v.value_id, v.count)).collect();
                assert_eq!(got, counts, "{what}");
            }
            Ok(())
        })
        .unwrap();
    }
}
