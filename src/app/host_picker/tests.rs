use super::*;

#[gpui::test]
fn view_switch_exposes_named_tabs_and_keyboard_activation(cx: &mut gpui::TestAppContext) {
    struct Switch(View);
    impl Render for Switch {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.0.control(cx, |this, view, cx| {
                this.0 = view;
                cx.notify();
            })
        }
    }
    cx.update(gpui_component::init);
    let (switch, cx) = cx.add_window_view(|_, _| Switch(View::List));
    cx.simulate_accessibility_activation();
    cx.run_until_parked();
    let tree = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap();
    let tree: serde_json::Value = serde_json::from_str(&tree).unwrap();
    let nodes = tree["nodes"].as_object().unwrap();
    let tabs: Vec<_> = nodes
        .values()
        .map(|node| &node["aria"])
        .filter(|aria| aria["role"] == "Tab")
        .collect();
    assert_eq!(tabs.len(), 4);
    for name in [
        tr!("file_picker.icons"),
        tr!("file_picker.list"),
        tr!("file_picker.columns"),
        tr!("file_picker.gallery"),
    ] {
        assert!(tabs.iter().any(|tab| tab["label"] == name));
    }
    cx.update(|window, cx| window.focus_next(cx));
    for (key, expected) in [
        ("right", View::Columns),
        ("end", View::Gallery),
        ("home", View::Icons),
        ("left", View::Gallery),
    ] {
        cx.simulate_keystrokes(key);
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        cx.read_entity(&switch, |switch, _| assert_eq!(switch.0, expected));
    }
}

#[test]
fn only_a_visible_replace_sheet_for_the_exact_host_path_can_authorize_a_write() {
    let pending = (PathBuf::from("dir/name.txt"), String::from("version"));
    let version = |sheet, path: &str| confirmed_version(sheet, Some(&pending), Path::new(path));
    for sheet in [None, Some(Sheet::Go), Some(Sheet::NewFolder)] {
        assert_eq!(version(sheet, "dir/name.txt"), None);
    }
    let replace = Some(Sheet::Replace);
    assert_eq!(version(replace, "dir/other.txt"), None);
    assert_eq!(version(replace, "dir/./name.txt"), None);
    assert_eq!(version(replace, "dir/name.txt").as_deref(), Some("version"));
    assert_eq!(confirmed_version(replace, None, &pending.0), None);
}

#[test]
fn larger_text_grows_virtual_rows_and_reserves_space_for_the_preview() {
    let small = Metrics::new(px(9.));
    let normal = Metrics::new(px(14.));
    let large = Metrics::new(px(24.));
    assert!(small.row_height >= tokens::size::ROW_COMPACT);
    assert!(large.row_height > normal.row_height);
    assert!(large.tile_height > normal.tile_height);
    assert!(large.filmstrip_height > normal.filmstrip_height);
    let mut prefs = Preferences {
        view: View::Icons,
        preview: false,
        ..Preferences::default()
    };
    let full = normal.stride(800., prefs);
    assert!(large.stride(800., prefs) < full);
    prefs.preview = true;
    assert!(normal.stride(800., prefs) < full);
    assert!(normal.show_preview(600.));
    assert!(!large.show_preview(600.));
    assert!(!large.show_gallery_details(600.));
    assert_eq!(large.stride(110., prefs), 1);
    for view in [View::List, View::Columns, View::Gallery] {
        prefs.view = view;
        assert_eq!(normal.stride(800., prefs), 1);
    }
}

#[test]
fn typing_a_name_collects_one_prefix_until_the_user_pauses() {
    let mut typed = interaction::TypeSelect::default();
    let start = Instant::now();
    assert_eq!(typed.push("Ä", start), "ä");
    assert_eq!(typed.push("文", start + Duration::from_millis(400)), "ä文");
    assert_eq!(typed.push("Z", start + Duration::from_secs(2)), "z");
}

#[gpui::test]
fn picker_wraps_in_both_directions_without_leaving_the_dialog(cx: &mut gpui::TestAppContext) {
    struct Form([FocusHandle; 5]);
    impl Render for Form {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let [outside, card, first, middle, last] = &self.0;
            div().child(div().track_focus(outside)).child(
                div()
                    .track_focus(card)
                    .tab_group()
                    .tab_stop(false)
                    .child(div().track_focus(first))
                    .child(div().track_focus(middle))
                    .child(div().track_focus(last)),
            )
        }
    }
    let (form, cx) = cx
        .add_window_view(|_, cx| Form(std::array::from_fn(|i| cx.focus_handle().tab_stop(i != 1))));
    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
        let [_, card, first, middle, last] = form.read(cx).0.clone();
        window.focus(&first, cx);
        for (reverse, expected) in [
            (true, &last),
            (true, &middle),
            (false, &last),
            (false, &first),
        ] {
            cycle_picker_focus(&card, &first, &last, reverse, window, cx);
            assert!(expected.is_focused(window));
        }
        // During Save As, both footer buttons are disabled while writing.
        cycle_picker_focus(&card, &first, &first, true, window, cx);
        assert!(first.is_focused(window));
    });
}

#[test]
fn only_the_exact_host_reply_can_be_accepted_without_navigating() {
    let folder = Some(Path::new("parent/child"));
    assert!(!needs_navigation(folder, "parent/child", false));
    for typed in [
        "",
        "Parent/child",
        "parent/child/",
        "parent/./child",
        "parent//child",
        r"parent\child",
    ] {
        assert!(needs_navigation(folder, typed, false));
    }
    assert!(needs_navigation(folder, "parent/child", true));
    assert!(needs_navigation(None, "", false));
}

#[test]
fn shift_selection_can_shrink_and_cross_its_original_anchor() {
    let mut selection = Selection::default();
    selection.select(4, false, false);
    for (lead, range) in [(8, 4..=8), (6, 4..=6), (2, 2..=4), (4, 4..=4)] {
        selection.select(lead, true, false);
        assert_eq!(selection.anchor, Some(4));
        assert_eq!(selection.lead, Some(lead));
        assert!(selection.indices.iter().copied().eq(range));
    }
    selection.select(7, false, false);
    selection.select(5, true, false);
    assert_eq!(selection.indices, BTreeSet::from([5, 6, 7]));
}

#[test]
fn toggling_preserves_display_order_and_never_leaves_an_unselected_lead() {
    let mut selection = Selection::default();
    selection.select(6, true, false);
    assert_eq!(selection.anchor, Some(6));
    selection.select(1, false, true);
    assert_eq!(selection.lead, Some(1));
    assert!(selection.indices.iter().copied().eq([1, 6]));
    selection.select(1, false, true);
    assert_eq!(selection.lead, Some(6));
    selection.select(6, false, true);
    assert!(selection.indices.is_empty());
    assert_eq!(selection.lead, None);
    selection.select(8, true, false);
    assert_eq!(selection.indices, BTreeSet::from([8]));
}

#[test]
fn browsing_history_retains_forward_destinations_until_a_new_visit() {
    let mut history = listing::History::default();
    let a = Path::new("A");
    let b = Path::new("B");
    let c = Path::new("C");
    history.commit(&Load::Visit(None), None, a);
    assert!(history.back.is_empty());
    history.commit(&Load::Visit(Some(b.into())), Some(a.into()), b);
    history.commit(&Load::Visit(Some(c.into())), Some(b.into()), c);
    history.commit(&Load::Back, Some(c.into()), b);
    for load in [
        Load::Refresh,
        Load::Search,
        Load::More,
        Load::Visit(Some(b.into())),
    ] {
        history.commit(&load, Some(b.into()), b);
        assert_eq!(history.back, VecDeque::from([a.to_owned()]));
        assert_eq!(history.forward, vec![c.to_owned()]);
    }
    history.commit(&Load::Forward, Some(b.into()), c);
    assert_eq!(history.back, VecDeque::from([a.to_owned(), b.to_owned()]));
    assert!(history.forward.is_empty());
    history.commit(&Load::Back, Some(c.into()), b);
    history.commit(&Load::Visit(None), Some(b.into()), Path::new("b"));
    assert!(history.forward.is_empty());
    assert_eq!(history.back.back().unwrap().as_os_str(), "B");
}

#[test]
fn history_evicts_the_oldest_directory_at_capacity() {
    let mut history = listing::History::default();
    for index in 0..65 {
        let old = PathBuf::from(index.to_string());
        let new = PathBuf::from((index + 1).to_string());
        history.commit(&Load::Visit(Some(new.clone())), Some(old), &new);
    }
    assert_eq!(history.back.len(), 64);
    assert_eq!(history.back.front().unwrap().as_os_str(), "1");
    assert_eq!(history.back.back().unwrap().as_os_str(), "64");
}

#[test]
fn save_copy_starts_at_the_source_on_the_host_os() {
    for (root, source, folder, name) in [
        ("/", "文档/例.md", "/文档", "例.md"),
        ("/repo", r"one\two.txt", "/repo", r"one\two.txt"),
        ("/repo/", r"src/a\b.rs", "/repo/src", r"a\b.rs"),
        (r"C:\", r"src\app.rs", r"C:\src", "app.rs"),
        (
            r"\\server\share",
            "dir/📁.txt",
            r"\\server\share\dir",
            "📁.txt",
        ),
    ] {
        let (parent, leaf) = source_parts(Path::new(root), source);
        // Path equality would treat Unix backslashes as separators on a Windows viewer.
        assert_eq!(parent.as_os_str(), folder);
        assert_eq!(leaf, name);
    }
}

#[test]
fn copy_target_uses_the_daemon_relative_folder_and_a_single_filename() {
    let at = |directory, separator, name| {
        copy_target(
            Some(Path::new(directory)),
            separator,
            name,
            "src/a.rs",
            false,
        )
    };
    assert_eq!(at("", "/", "a.rs").unwrap().as_os_str(), "a.rs");
    assert_eq!(
        at("src", "/", r"a\b.rs").unwrap().as_os_str(),
        r"src/a\b.rs"
    );
    assert_eq!(at(r"a\b", "\\", "c").unwrap().as_os_str(), r"a\b\c");
    for name in ["", ".", "..", "/root", "a/b", r"a\b"] {
        assert!(at("src", "\\", name).is_none());
    }
    assert!(at("src", "/", "a.rs").is_none());
    assert!(copy_target(None, "/", "new.rs", "src/a.rs", false).is_none());
    // Older daemons receive the entire user-supplied relative path as before.
    assert_eq!(
        copy_target(None, "", "lib/new.rs", "src/a.rs", true)
            .unwrap()
            .as_os_str(),
        "lib/new.rs"
    );
    assert!(copy_target(None, "", "src/a.rs", "src/a.rs", true).is_none());
}

#[test]
fn legacy_pages_keep_host_order_and_cursor_without_inventing_metadata() {
    let make_entry = |name: &str, is_dir| launcher_client::workspace::WorkingTreeEntry {
        name: name.to_owned(),
        is_dir,
        relative_path: name.to_owned(),
        absolute_path: format!(r"C:\Host\{name}").into(),
        expanded: false,
        depth: 0,
    };
    let page = Page::from_reply(WorkspaceResult::DirectoryPage {
        path: r"C:\Host".into(),
        parent: Some(r"C:\".into()),
        home: r"C:\Home".into(),
        filesystem_root: r"C:\".into(),
        entries: vec![
            make_entry("build.rs", true),
            make_entry("Shot.PNG", false),
            make_entry(".env", false),
        ],
        next_cursor: Some("page-two".into()),
    })
    .unwrap();
    assert_eq!(page.path.as_os_str(), r"C:\Host");
    assert_eq!(page.cursor.as_deref(), Some("page-two"));
    assert_eq!(page.entries.len(), 3);
    let folder = &page.entries[0].entry;
    assert!(folder.is_dir && folder.kind.is_empty());
    let file = &page.entries[1].entry;
    assert_eq!(file.absolute_path.as_os_str(), r"C:\Host\Shot.PNG");
    assert_eq!(file.kind, "png");
    assert_eq!((file.size, file.modified, file.created), (None, None, None));
    assert!(page.entries[2].entry.kind.is_empty());
    assert!(Page::from_reply(WorkspaceResult::Ack).is_err());
}
