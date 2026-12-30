use super::*;
use std::env;

fn scratch() -> Result<Scratch> {
    let path = env::temp_dir().join(format!("ag-test-{:016x}", rand::random::<u64>()));
    fs::create_dir_all(&path)?;
    Ok(Scratch(path))
}

#[test]
fn markdown_media_is_offline_and_scoped() -> Result<()> {
    let work = scratch()?;
    let brain = work.0.join("brain");
    fs::create_dir(&brain)?;
    let mut media = Media::new(brain.clone(), false);
    image::RgbImage::new(5, 3).save(brain.join("image 1.png"))?;
    fs::copy(brain.join("image 1.png"), work.0.join("secret.png"))?;
    let text=media.rewrite("start ![A](image%201.png) then ![B](image%201.png) end\n\n![C](../secret.png) ![D](https://example.org/p.png)\n\n`![no](bad.png)`");
    assert_eq!(media.files.len(), 1);
    assert_eq!(media.missing, 2);
    assert_eq!(text.matches("image-0001.png").count(), 2);
    assert!(
        text.contains(" end") && text.contains("![no](bad.png)") && !text.contains("secret.png")
    );
    assert!(media.unplaced().is_empty());
    Ok(())
}

#[test]
fn failed_save_cannot_touch_source_or_its_hard_link() -> Result<()> {
    let work = scratch()?;
    let root = work.0.join("data");
    let dir = root.join("brain/test");
    fs::create_dir_all(&dir)?;
    let src = dir.join("notes.md");
    fs::write(&src, "preserve me")?;
    let linked = work.0.join("linked.md");
    fs::hard_link(&src, &linked)?;
    let chat = Chat {
        media: Media::new(dir, false),
        messages: vec![],
        extra: vec![],
        legacy: false,
    };
    for bad in [
        &src,
        &linked,
        &root.join("new.md"),
        &work.0.join("missing/new.md"),
    ] {
        assert!(save(&chat, "test", Format::Markdown, bad, &work.0, false).is_err());
        assert_eq!(fs::read_to_string(&src)?, "preserve me");
    }
    assert!(!root.join("new.md").exists());
    Ok(())
}
#[test]
fn old_index_all_chunks_in_step_order() -> Result<()> {
    let work = scratch()?;
    let key = "antigravity:11111111-2222-3333-4444-555555555555";
    {
        let db = rusqlite::Connection::open(work.0.join("conversation_summaries.db"))?;
        db.execute_batch("CREATE TABLE conversations_fts (conversation_id,chunk_index,user_step_byte_offsets,agent_step_byte_offsets,user_body,agent_body)")?;
        for n in (0..120).rev() {
            let a = n * 4;
            db.execute(
                "INSERT INTO conversations_fts VALUES(?,?,?,?,?,?)",
                rusqlite::params![
                    super::super::id(key),
                    n,
                    format!("[[{a},0],[{},4]]", a + 2),
                    format!("[[{},0],[{},4]]", a + 1, a + 3),
                    "甲\n乙\n",
                    format!("丙\n丁{n}\n")
                ],
            )?;
        }
    }
    let c = read(&work.0, key, true)?;
    assert_eq!(c.messages.len(), 480);
    assert_eq!(c.messages[2].body, "乙");
    assert_eq!(c.messages.last().unwrap().body, "丁119");
    assert!(read(&work.0, "antigravity:../../", true).is_err());
    Ok(())
}

#[test]
fn no_active_markup_or_metadata_in_html() {
    let chat = Chat {
        messages: vec![Message {
            body:
                "<script>alert(0)</script>\n\n[click](javascript:alert)\n\n|a|b|\n|-|-|\n|中文|ok|"
                    .into(),
            ..Default::default()
        }],
        media: Media::default(),
        extra: vec![],
        legacy: false,
    };
    let html = render::document("<iframe>", &chat, Format::Html, true);
    assert!(html.contains("<table>") && html.contains("中文"));
    assert!(
        !html.contains("<script") && !html.contains("javascript:") && !html.contains("<iframe>")
    );
}

// Opt-in local smoke test. No customer data or paths in the test fixtures.
#[test]
#[ignore]
fn local_export() -> Result<()> {
    let dir = env::temp_dir();
    let key = env::var("AG_EXPORT_TEST_KEY")?;
    let root = env::var_os("AG_EXPORT_TEST_ROOT")
        .map(PathBuf::from)
        .map_or_else(root, Ok)?;
    let prefix = env::var("AG_EXPORT_TEST_PREFIX")?;
    let mut count = 0;
    for format in [Format::Html, Format::Markdown, Format::Text, Format::Pdf] {
        let inline = matches!(format, Format::Html | Format::Pdf);
        let chat = read(&root, &key, inline)?;
        let users = chat.messages.iter().filter(|m| m.user).count();
        let pics = chat.media.files.len();
        let n = chat.messages.len();
        if count != 0 {
            assert_eq!(count, n);
        }
        count = n;
        let path = dir.join(format!("{prefix}.{}", format.extension()));
        save(
            &chat,
            "会话导出验证 / Antigravity",
            format,
            &path,
            &dir,
            true,
        )?;
        eprintln!(
            "{format:?} messages={n} users={users} images={pics} missing={} unplaced={} bytes={}",
            chat.media.missing,
            chat.extra.len(),
            fs::metadata(&path)?.len()
        );
    }
    Ok(())
}
