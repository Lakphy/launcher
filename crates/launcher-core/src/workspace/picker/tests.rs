use super::*;

fn fixture() -> PathBuf {
    let root = std::env::temp_dir().join(format!("launcher-picker-{}", Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    fs::canonicalize(root).unwrap()
}

fn page(
    root: &Path,
    path: &Path,
    query: &str,
    hidden: bool,
    sort: PickerSort,
    descending: bool,
    cursor: Option<String>,
) -> anyhow::Result<WorkspaceResult> {
    execute(WorkspaceOperation::BrowsePicker {
        path: Some(path.into()),
        scope: Some(root.into()),
        query: query.into(),
        hidden,
        sort,
        descending,
        cursor,
        limit: 2,
    })
}

#[test]
fn listing_is_sorted_before_paging_and_carries_host_metadata() {
    let root = fixture();
    let dir = root.join("Docs");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(dir.join("Folder")).unwrap();
    fs::write(dir.join("Sheet10.TXT"), b"0123456789").unwrap();
    fs::write(dir.join("Sheet2.rs"), b"12").unwrap();
    fs::write(dir.join(".hidden"), b"0").unwrap();
    let browse = |cursor, sort| page(&root, &dir, "", false, sort, false, cursor);
    let WorkspaceResult::PickerPage {
        entries,
        next_cursor,
        total,
        ancestors,
        parent,
        filesystem_root,
        relative,
        path,
        separator,
        places,
        ..
    } = browse(None, PickerSort::Name).unwrap()
    else {
        panic!()
    };
    assert_eq!(path, dir);
    assert_eq!(parent.as_ref(), Some(&root));
    assert_eq!(filesystem_root, root);
    assert_eq!(ancestors, [root.clone(), dir.clone()]);
    assert_eq!(relative.as_deref(), Some(Path::new("Docs")));
    assert_eq!(separator, std::path::MAIN_SEPARATOR.to_string());
    assert!(places.is_empty());
    assert_eq!(total, 3);
    assert_eq!(entries.len(), 2);
    assert!(entries[0].is_dir);
    assert_eq!(entries[0].size, None);
    assert_eq!(entries[1].name, "Sheet2.rs");
    assert_eq!(entries[1].absolute_path, dir.join("Sheet2.rs"));
    assert_eq!(entries[1].size, Some(2));
    assert_eq!(entries[1].kind, "rs");
    assert!(entries[1].modified.is_some());
    assert!(!entries[1].is_symlink);
    assert!(next_cursor.is_some());
    let WorkspaceResult::PickerPage {
        entries,
        next_cursor: last,
        total,
        ..
    } = browse(next_cursor.clone(), PickerSort::Name).unwrap()
    else {
        panic!()
    };
    assert_eq!(total, 3);
    assert_eq!(entries[0].name, "Sheet10.TXT");
    assert_eq!(entries[0].kind, "txt");
    assert!(last.is_none());
    assert!(browse(next_cursor, PickerSort::Name).is_err());

    let WorkspaceResult::PickerPage { next_cursor, .. } = browse(None, PickerSort::Name).unwrap()
    else {
        panic!()
    };
    assert!(browse(next_cursor, PickerSort::Kind).is_err());
    let WorkspaceResult::PickerPage { entries, total, .. } =
        page(&root, &dir, "sHEEt", false, PickerSort::Size, true, None).unwrap()
    else {
        panic!()
    };
    assert_eq!(total, 2);
    assert_eq!(entries[0].name, "Sheet10.TXT");
    let WorkspaceResult::PickerPage { entries, total, .. } =
        page(&root, &dir, ".HID", true, PickerSort::Modified, false, None).unwrap()
    else {
        panic!()
    };
    assert_eq!(total, 1);
    assert_eq!(entries[0].name, ".hidden");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn scoped_navigation_and_folder_creation_cannot_leave_the_workspace() {
    let base = fixture();
    let root = base.join("project");
    fs::create_dir(&root).unwrap();
    let create = |parent: &Path, name: &str| {
        let op = WorkspaceOperation::CreatePickerFolder {
            parent: parent.into(),
            name: name.into(),
            scope: Some(root.clone()),
        };
        assert!(op.is_mutation());
        execute(op)
    };
    for invalid in ["", " ", ".", "..", "./sibling", "child/", "../other"] {
        assert!(create(&root, invalid).is_err(), "{invalid}");
    }
    assert!(create(&base, "outside").is_err());
    assert!(!base.join("outside").exists());
    let WorkspaceResult::PickerFolder { path } = create(&root, "New folder").unwrap() else {
        panic!()
    };
    assert_eq!(path, root.join("New folder"));
    assert!(path.is_dir());
    assert!(create(&root, "New folder").is_err());
    let browse =
        |scope: &Path, path: &Path| page(scope, path, "", true, PickerSort::Name, false, None);
    assert!(browse(&root, &base).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&base, root.join("escape")).unwrap();
        std::os::unix::fs::symlink(&root, base.join("alias")).unwrap();
        assert!(browse(&root, &root.join("escape")).is_err());
        assert!(create(&root.join("escape"), "outside").is_err());
        assert!(browse(&base.join("alias"), &path).is_ok());
    }
    let WorkspaceResult::PickerPage {
        entries,
        parent,
        ancestors,
        relative,
        ..
    } = browse(&root, &root).unwrap()
    else {
        panic!()
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(parent, None);
    assert_eq!(ancestors, [root]);
    assert_eq!(relative, Some(PathBuf::new()));
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn save_copy_refuses_the_source_including_aliases_and_rechecks_replacement() {
    let root = fixture();
    fs::write(root.join("source"), "old").unwrap();
    fs::hard_link(root.join("source"), root.join("alias")).unwrap();
    let copy = |name: &str, expected_version| {
        let op = WorkspaceOperation::SavePickerCopy {
            root: root.clone(),
            relative_path: name.into(),
            source: "source".into(),
            content: "new".into(),
            expected_version,
        };
        assert!(op.is_mutation());
        execute(op)
    };
    assert!(copy("source", None).is_err());
    assert!(copy("alias", None).is_err());
    if root.join("SOURCE").exists() {
        assert!(copy("SOURCE", None).is_err());
        fs::write(root.join("Other"), "old").unwrap();
        let WorkspaceResult::FileExists { version } = copy("other", None).unwrap() else {
            panic!()
        };
        assert!(matches!(
            copy("other", Some(version)).unwrap(),
            WorkspaceResult::TextFileWritten { .. }
        ));
        assert_eq!(fs::read_to_string(root.join("Other")).unwrap(), "new");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&root, root.join("mirror")).unwrap();
        assert!(copy("mirror/source", None).is_err());
    }
    fs::write(root.join("target"), "old").unwrap();
    let WorkspaceResult::FileExists { version } = copy("target", None).unwrap() else {
        panic!()
    };
    fs::remove_file(root.join("target")).unwrap();
    fs::hard_link(root.join("source"), root.join("target")).unwrap();
    assert!(copy("target", Some(version)).is_err());
    assert!(matches!(
        copy("fresh", None).unwrap(),
        WorkspaceResult::TextFileWritten { .. }
    ));
    assert_eq!(fs::read_to_string(root.join("fresh")).unwrap(), "new");
    assert_eq!(fs::read_to_string(root.join("source")).unwrap(), "old");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn portable_name_order_handles_numeric_runs_without_integer_overflow() {
    assert_eq!(natural_cmp(b"doc2.txt", b"doc10.txt"), Ordering::Less);
    assert_eq!(natural_cmp(b"a02b3", b"a2b2"), Ordering::Greater);
    assert_eq!(natural_cmp(&[b'9'; 100], &[b'1'; 101]), Ordering::Less);
}

#[test]
fn selected_item_info_is_read_only_and_scoped() {
    let base = fixture();
    let folder = base.join("project");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("note.txt"), b"body").unwrap();
    fs::write(base.join("outside.txt"), b"private").unwrap();
    let inspect = |parent: &Path, name: &str| {
        let op = WorkspaceOperation::InspectPickerItem {
            parent: parent.into(),
            name: name.into(),
            scope: Some(folder.clone()),
        };
        assert!(!op.is_mutation());
        execute(op)
    };
    let WorkspaceResult::PickerInfo { allocated_size, .. } = inspect(&folder, "note.txt").unwrap()
    else {
        panic!()
    };
    if cfg!(unix) {
        assert!(allocated_size.is_some());
    }
    assert!(inspect(&folder, "../outside.txt").is_err());
    assert!(inspect(&base, "outside.txt").is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.join("outside.txt"), folder.join("escape")).unwrap();
        assert!(inspect(&folder, "escape").is_err());
    }
    assert_eq!(fs::read(folder.join("note.txt")).unwrap(), b"body");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn thumbnails_keep_request_order_validate_images_and_center_bgra_pixels() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use image::{ImageEncoder as _, RgbImage, Rgba, RgbaImage, codecs::jpeg::JpegEncoder};
    use launcher_protocol::workspace::{
        PICKER_THUMBNAIL_BATCH, PICKER_THUMBNAIL_EDGE, PICKER_THUMBNAIL_FILE_LIMIT,
    };

    let base = fixture();
    let parent = base.join("images");
    fs::create_dir(&parent).unwrap();
    let tiny = RgbaImage::from_pixel(1, 2, Rgba([11, 22, 33, 128]));
    tiny.save(parent.join("tiny.png")).unwrap();
    tiny.save(base.join("outside.png")).unwrap();
    fs::copy(parent.join("tiny.png"), parent.join("mismatch.gif")).unwrap();
    fs::write(parent.join("broken.webp"), b"RIFF\xFF\xFF\xFF\xFFWEBP").unwrap();
    fs::File::create(parent.join("huge.png"))
        .unwrap()
        .set_len(PICKER_THUMBNAIL_FILE_LIMIT + 1)
        .unwrap();
    RgbImage::new(8193, 1)
        .save(parent.join("too-wide.png"))
        .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(parent.join("tiny.png"), parent.join("link.png")).unwrap();
    let request = |names: &[&str]| {
        let op = WorkspaceOperation::PickerThumbnails {
            parent: parent.clone(),
            scope: Some(parent.clone()),
            names: names.iter().map(|s| (*s).to_owned()).collect(),
        };
        assert!(!op.is_mutation());
        execute(op)
    };
    assert!(request(&["tiny.png"; PICKER_THUMBNAIL_BATCH + 1]).is_err());
    assert!(thumbnails(&base, &["outside.png".into()], Some(&parent)).is_err());
    let WorkspaceResult::PickerThumbnails { images } = request(&[
        "../outside.png",
        "mismatch.gif",
        "tiny.png",
        "missing.png",
        "broken.webp",
        "huge.png",
        "too-wide.png",
        "link.png",
    ])
    .unwrap() else {
        panic!()
    };
    assert_eq!(images.len(), 8);
    assert!(
        images
            .iter()
            .enumerate()
            .all(|(i, value)| value.is_some() == (i == 2))
    );
    let pixels = STANDARD.decode(images[2].as_ref().unwrap()).unwrap();
    let edge = PICKER_THUMBNAIL_EDGE as usize;
    assert_eq!(pixels.len(), edge * edge * 4);
    for (i, pixel) in pixels.chunks_exact(4).enumerate() {
        if (edge / 4..edge * 3 / 4).contains(&(i % edge)) {
            assert_eq!(pixel, [33, 22, 11, 128]);
        } else {
            assert_eq!(pixel, [0; 4]);
        }
    }

    // TIFF orientation 6 in an EXIF segment rotates a 1x2 photo to 2x1.
    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new(&mut jpeg);
    encoder
        .set_exif_metadata(vec![
            b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
        ])
        .unwrap();
    encoder.encode_image(&RgbImage::new(1, 2)).unwrap();
    fs::write(parent.join("rotated.jpg"), jpeg).unwrap();
    tiny.save(parent.join("tiny.gif")).unwrap();
    tiny.save(parent.join("tiny.webp")).unwrap();
    let WorkspaceResult::PickerThumbnails { images } =
        request(&["tiny.gif", "rotated.jpg", "tiny.webp"]).unwrap()
    else {
        panic!()
    };
    assert!(images.iter().all(Option::is_some));
    let rotated = STANDARD.decode(images[1].as_ref().unwrap()).unwrap();
    assert_eq!(rotated[4 * (edge / 2) + 3], 0);
    assert_eq!(rotated[4 * (edge * (edge / 2)) + 3], 255);
    fs::remove_dir_all(base).unwrap();
}
