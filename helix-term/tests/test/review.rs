use helix_term::application::Application;
use helix_view::review::{ReviewRev, ThreadId};

#[tokio::test(flavor = "multi_thread")]
async fn regression_switching_conversations_clears_a_save_block() -> anyhow::Result<()> {
    let repo = GitRepoFixture::new()?;
    repo.write_file("file.txt", "one\n")?;
    repo.commit_all("initial")?;
    let _cwd = CwdGuard::enter(repo.path()).await?;
    let mut app = AppBuilder::new()
        .with_file(repo.file("file.txt"), None)
        .build()?;
    let mut harness = AppTestHarness::new();
    for claimed in [false, true] {
        if claimed {
            assert!(
                harness
                    .send_keys(&mut app, ":review-session broken<ret>")
                    .await?
            );
        }
        app.editor.diff.reviews.save_blocked = true;
        assert!(
            harness
                .send_keys(&mut app, ":review-session clean<ret>")
                .await?
        );
        assert!(!app.editor.diff.reviews.save_blocked);
    }
    harness.close(&mut app).await?;
    Ok(())
}

use super::*;

fn thread_count(app: &Application) -> usize {
    app.editor.diff.reviews.len()
}

fn only_thread_rev(app: &Application) -> ReviewRev {
    app.editor
        .diff
        .reviews
        .iter()
        .next()
        .expect("expected a review thread")
        .rev
        .clone()
}

fn only_thread_draft(app: &Application) -> Option<&str> {
    app.editor
        .diff
        .reviews
        .iter()
        .next()
        .expect("expected a review thread")
        .draft
        .as_deref()
}

fn only_thread_line(app: &Application) -> u32 {
    app.editor
        .diff
        .reviews
        .iter()
        .next()
        .expect("expected a review thread")
        .line
}

fn focused_cursor_line(app: &Application) -> usize {
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    doc.selection(view.id)
        .primary()
        .cursor_line(doc.text().slice(..))
}

fn focused_file_name(app: &Application) -> String {
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    doc.path()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn place_cursor(app: &mut Application, line: usize) {
    let view_id = app.editor.tree.focus;
    let doc_id = app.editor.tree.get(view_id).doc;
    let doc = app.editor.document_mut(doc_id).unwrap();
    let last = doc.text().len_lines().saturating_sub(1);
    let pos = doc.text().line_to_char(line.min(last));
    doc.set_selection(view_id, Selection::point(pos));
}

fn focused_review_rev(app: &Application) -> ReviewRev {
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    view.review_identity(doc, &app.editor.diff.views)
        .expect("focused view should have a review identity")
        .1
}

/// The virtual-row plan for the focused view, or `None` when it wants no rows.
fn focused_plan_row_count(app: &Application) -> usize {
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    let theme = &app.editor.theme;
    let loader = app.editor.syn_loader.clone();
    let mut layout = |text: &str, width: usize| {
        helix_term::ui::layout_agent_markdown(text, width, theme, loader.clone())
    };
    view.virtual_row_plan(
        doc,
        &app.editor.diff.views,
        &app.editor.documents,
        &app.editor.tree,
        &app.editor.diff.reviews,
        None,
        Some(&mut layout),
    )
    .map_or(0, |plan| {
        (0..doc.text().len_lines())
            .map(|line| plan.rows_at(line).len())
            .sum()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn comment_renders_in_a_plain_buffer_with_no_diff() -> anyhow::Result<()> {
    // The row plan used to be gated on the view being a diff pane, which would
    // have made commenting impossible on a clean worktree.
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "alpha\nbeta\ngamma\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    assert_eq!(thread_count(&app), 0);
    assert_eq!(focused_plan_row_count(&app), 0);

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why this branch?<C-s>").await?);

    assert_eq!(thread_count(&app), 1, "comment was not stored");
    assert!(
        focused_plan_row_count(&app) > 0,
        "comment reserved no rows in a buffer with no diff view"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn single_pane_diff_keeps_working_side_comments() -> anyhow::Result<()> {
    // Single-pane Space-g reuses the working view for both ids; comments
    // made in the file must stay on the working tree and visible there.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\n")?;
    repo.commit_all("initial")?;
    repo.write_file("tracked.rs", "fn one() { changed }\n")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why this line?<C-s>").await?);
    assert_eq!(thread_count(&app), 1);
    assert_eq!(only_thread_rev(&app), ReviewRev::Worktree);
    assert!(focused_plan_row_count(&app) > 0);

    assert!(harness.send_keys(&mut app, "<space>g").await?);
    assert!(harness.wait_for_idle(&mut app).await?);
    assert!(harness.send_keys(&mut app, "<ret>").await?);

    assert_eq!(
        app.editor.diff.views.len(),
        1,
        "default diff is single-pane"
    );
    let view_id = app.editor.tree.focus;
    let diff_state = &app.editor.diff.views[&view_id];
    assert_eq!(
        diff_state.base_view_id, diff_state.working_view_id,
        "single-pane reuses the working view for both ids"
    );
    assert_eq!(
        thread_count(&app),
        1,
        "opening the diff must not create a second thread"
    );
    assert_eq!(only_thread_rev(&app), ReviewRev::Worktree);
    assert_eq!(focused_review_rev(&app), ReviewRev::Worktree);
    assert!(
        focused_plan_row_count(&app) > 0,
        "in-file comments must still render in a single-pane diff"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn buffer_diff_comments_use_the_real_path() -> anyhow::Result<()> {
    // Buffer diffs used to leave working_path empty, so comments were keyed
    // under PathBuf::new() and disappeared once the diff closed.
    use helix_view::editor::Action;

    let base_file = tempfile::NamedTempFile::new()?;
    let working_file = tempfile::NamedTempFile::new()?;
    std::fs::write(base_file.path(), "base one\nbase two\n")?;
    std::fs::write(working_file.path(), "work one\nwork two\n")?;

    let mut app = AppBuilder::new()
        .with_file(working_file.path(), None)
        .build()?;
    let mut harness = AppTestHarness::new();

    let working_doc = app.editor.tree.get(app.editor.tree.focus).doc;
    let base_doc = app.editor.open(base_file.path(), Action::Load)?;

    app.editor
        .open_buffer_diff_view(base_doc, working_doc, Some(true))
        .expect("buffer diff should open");
    harness
        .pump(&mut app, std::time::Duration::from_millis(400))
        .await;

    let working_path = {
        let view_id = app.editor.tree.focus;
        let state = &app.editor.diff.views[&view_id];
        assert!(
            !state.working_path.as_os_str().is_empty(),
            "buffer diffs must record the working document's path"
        );
        state.working_path.clone()
    };

    harness
        .send_keys_pumping(
            &mut app,
            "<space>mRc",
            std::time::Duration::from_millis(300),
        )
        .await?;
    harness
        .send_keys_pumping(
            &mut app,
            "about the working file<C-s>",
            std::time::Duration::from_millis(300),
        )
        .await?;

    assert_eq!(thread_count(&app), 1);
    let thread = app.editor.diff.reviews.iter().next().unwrap();
    assert_eq!(thread.file, working_path);
    assert_eq!(thread.rev, ReviewRev::Worktree);
    assert!(focused_plan_row_count(&app) > 0);

    let view_id = app.editor.tree.focus;
    assert!(app.editor.close_diff_view(view_id));
    assert!(
        app.editor.diff.views.is_empty(),
        "leaving the diff should drop the diff views"
    );

    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    assert_eq!(doc.id(), working_doc);
    assert_eq!(
        doc.path().map(|p| p.as_path()),
        Some(working_path.as_path()),
        "the working buffer should still be the focused file"
    );
    assert_eq!(thread_count(&app), 1);
    assert_eq!(
        app.editor.diff.reviews.iter().next().unwrap().file,
        working_path
    );
    assert!(
        focused_plan_row_count(&app) > 0,
        "the comment must still render after leaving the buffer diff"
    );

    let _ = app.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_on_the_base_pane_lasts_for_the_session() -> anyhow::Result<()> {
    // The left pane is HEAD's snapshot, and a comment on a commit is not kept:
    // it claims nothing, is never saved, and must still anchor on the base
    // document rather than seed onto the working one.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.txt", "one\ntwo\nthree\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("base-pane")?;
    repo.write_file("tracked.txt", "one\ntwo changed\nthree\n")?;
    let head = repo.rev_parse("HEAD")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.txt");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    app.editor
        .open_diff_view(&path, "HEAD", Some(true))
        .expect("split diff should open");
    // The differ can keep requesting redraws, so wait_for_idle is unusable
    // until it settles; pump instead of requiring idle.
    harness
        .pump(&mut app, std::time::Duration::from_millis(400))
        .await;
    assert_eq!(app.editor.diff.views.len(), 2, "expected a split diff");

    let (base_view, base_doc, working_doc) = {
        let view_id = app.editor.tree.focus;
        let state = &app.editor.diff.views[&view_id];
        assert_ne!(
            state.base_view_id, state.working_view_id,
            "split panes must be distinct views"
        );
        (state.base_view_id, state.base_doc_id, state.working_doc_id)
    };

    app.editor.focus(base_view);
    // The pane shows HEAD's text, so it is HEAD's commit, by its hash: `HEAD`
    // itself moves on at the next commit and the text in the pane does not.
    assert_eq!(focused_review_rev(&app), ReviewRev::Commit(head.clone()));

    harness
        .send_keys_pumping(
            &mut app,
            "<space>mRc",
            std::time::Duration::from_millis(300),
        )
        .await?;
    harness
        .send_keys_pumping(
            &mut app,
            "old two<C-s>",
            std::time::Duration::from_millis(300),
        )
        .await?;

    assert!(
        app.editor.diff.session.is_none(),
        "a comment on a commit claims no conversation"
    );
    let shown = app
        .editor
        .shown_review_conversation()
        .cloned()
        .expect("the branch's conversation is on screen");
    assert_eq!(thread_count(&app), 1);
    assert_eq!(only_thread_rev(&app), ReviewRev::Commit(head.clone()));
    assert_eq!(
        app.editor.document(base_doc).unwrap().review_anchors.len(),
        1,
        "the comment must be anchored on the base document"
    );
    assert!(
        app.editor
            .document(working_doc)
            .unwrap()
            .review_anchors
            .is_empty(),
        "a comment on HEAD must not seed onto the working document"
    );
    assert!(focused_plan_row_count(&app) > 0);

    assert!(app
        .editor
        .diff
        .reviews
        .iter()
        .all(|thread| thread.temporary));
    app.editor.save_reviews();
    let dir = helix_view::review::session::review_dir();
    assert!(
        !dir.join(format!("{}.threads.json", shown.uuid)).exists(),
        "nothing is written for a comment that is not kept"
    );

    app.editor
        .document_mut(base_doc)
        .unwrap()
        .review_anchors
        .clear();
    app.editor
        .document_mut(working_doc)
        .unwrap()
        .review_anchors
        .clear();
    app.editor.seed_review_anchors(base_doc);
    app.editor.seed_review_anchors(working_doc);
    assert_eq!(
        app.editor.document(base_doc).unwrap().review_anchors.len(),
        1,
        "reseed must put HEAD's threads back on the base document"
    );
    assert!(
        app.editor
            .document(working_doc)
            .unwrap()
            .review_anchors
            .is_empty(),
        "reseed must not copy HEAD's threads onto the working document"
    );

    // :q! via harness.close waits for the event loop to exit; a split differ
    // that is still redrawing never goes idle, so the 2s close timeout fires.
    let _ = app.close().await;
    remove_saved(&[&shown.uuid]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn split_diff_prompts_quote_the_matching_side() -> anyhow::Result<()> {
    // compose_prompt used to ignore which pane a comment was on and always
    // quote the working tree, so a comment on the old pane sent the new text
    // at that line.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.txt", "one\ntwo\nthree\n")?;
    repo.commit_all("initial")?;
    repo.write_file("tracked.txt", "one\ntwo changed\nthree\n")?;
    let head = repo.rev_parse("HEAD")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.txt");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    app.editor
        .open_diff_view(&path, "HEAD", Some(true))
        .expect("split diff should open");
    harness
        .pump(&mut app, std::time::Duration::from_millis(400))
        .await;

    let (base_view, working_view) = {
        let view_id = app.editor.tree.focus;
        let state = &app.editor.diff.views[&view_id];
        (state.base_view_id, state.working_view_id)
    };

    app.editor.focus(base_view);
    harness
        .send_keys_pumping(&mut app, "ggj", std::time::Duration::from_millis(200))
        .await?;
    harness
        .send_keys_pumping(
            &mut app,
            "<space>mRc",
            std::time::Duration::from_millis(300),
        )
        .await?;
    harness
        .send_keys_pumping(
            &mut app,
            "old two<C-s>",
            std::time::Duration::from_millis(300),
        )
        .await?;

    app.editor.focus(working_view);
    harness
        .send_keys_pumping(&mut app, "ggj", std::time::Duration::from_millis(200))
        .await?;
    harness
        .send_keys_pumping(
            &mut app,
            "<space>mRc",
            std::time::Duration::from_millis(300),
        )
        .await?;
    harness
        .send_keys_pumping(
            &mut app,
            "new two<C-s>",
            std::time::Duration::from_millis(300),
        )
        .await?;

    assert_eq!(app.editor.diff.reviews.pending_count(), 2);
    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    harness
        .send_keys_pumping(
            &mut app,
            "<space>mRS",
            std::time::Duration::from_millis(400),
        )
        .await?;

    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 2, "both drafts should be sent");

    let base_prompt = sent
        .iter()
        .find(|(_, prompt, _)| prompt.contains("old two"))
        .map(|(_, prompt, _)| prompt.as_str())
        .expect("base comment was sent");
    let working_prompt = sent
        .iter()
        .find(|(_, prompt, _)| prompt.contains("new two"))
        .map(|(_, prompt, _)| prompt.as_str())
        .expect("working comment was sent");

    assert!(
        base_prompt.contains(&format!("revision: commit {head}")),
        "base comment must name the commit it is about:\n{base_prompt}"
    );
    assert!(
        !base_prompt.contains("two changed"),
        "base comment must quote the old text, not the working tree:\n{base_prompt}"
    );
    assert!(
        base_prompt.contains("two"),
        "base comment should still quote the old line:\n{base_prompt}"
    );

    assert!(
        working_prompt.contains("revision: working tree"),
        "working comment must be tagged as the working tree:\n{working_prompt}"
    );
    assert!(
        working_prompt.contains("two changed"),
        "working comment must quote the working-tree text:\n{working_prompt}"
    );

    let _ = app.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_s_sends_a_saved_draft_from_the_comment_line() -> anyhow::Result<()> {
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\n")?;
    repo.commit_all("initial")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    assert_eq!(app.editor.diff.reviews.pending_count(), 1);
    assert!(sent.lock().unwrap().is_empty(), "saving must not send");

    // Closed the box: Ctrl-S / Ctrl-Shift-S now land in normal mode.
    assert!(app.editor.diff.reviews.composing.is_none());
    assert!(harness.send_keys(&mut app, "<C-S-s>").await?);
    assert_eq!(sent.lock().unwrap().len(), 1);
    assert_eq!(app.editor.diff.reviews.pending_count(), 0);

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn saving_a_draft_can_be_reopened_for_editing() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(
        harness
            .send_keys(&mut app, "why this?<ret>still<C-s>")
            .await?
    );
    assert!(app.editor.diff.reviews.composing.is_none());
    assert_eq!(
        app.editor
            .diff
            .reviews
            .iter()
            .next()
            .unwrap()
            .draft
            .as_deref(),
        Some("why this?\nstill")
    );

    // `c` brings the saved text back, caret at the end of the last line.
    // A blank box would keep only the characters typed this time.
    assert!(harness.send_keys(&mut app, "c").await?);
    assert!(app.editor.diff.reviews.composing.is_some());
    assert!(harness.send_keys(&mut app, " more<C-s>").await?);
    assert_eq!(
        app.editor
            .diff
            .reviews
            .iter()
            .next()
            .unwrap()
            .draft
            .as_deref(),
        Some("why this?\nstill more")
    );

    // Esc abandons the keystrokes and leaves the saved draft.
    assert!(harness.send_keys(&mut app, "c").await?);
    assert!(harness.send_keys(&mut app, "nope<esc>").await?);
    assert!(app.editor.diff.reviews.composing.is_none());
    assert_eq!(
        app.editor
            .diff
            .reviews
            .iter()
            .next()
            .unwrap()
            .draft
            .as_deref(),
        Some("why this?\nstill more")
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_shift_s_in_the_box_sends_only_that_thread() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    // Draft on line 1, leave it unsent.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "leave pending<C-s>").await?);
    assert_eq!(app.editor.diff.reviews.pending_count(), 1);

    // Ctrl-Shift-S in the box on line 0 should send only this new comment.
    assert!(harness.send_keys(&mut app, "gg").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "send this<C-S-s>").await?);

    let sent = sent.lock().unwrap();
    assert_eq!(
        sent.len(),
        1,
        "in-box Ctrl-Shift-S must not flush every draft"
    );
    assert!(
        sent[0].1.contains("send this"),
        "the comment just typed should be the one sent:\n{}",
        sent[0].1
    );
    assert!(
        !sent[0].1.contains("leave pending"),
        "the other draft must stay unsent:\n{}",
        sent[0].1
    );
    drop(sent);

    assert_eq!(app.editor.diff.reviews.pending_count(), 1);
    let pending = app
        .editor
        .diff
        .reviews
        .pending()
        .next()
        .expect("the first draft should still be pending");
    assert_eq!(pending.draft.as_deref(), Some("leave pending"));

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn collapsing_a_thread_shrinks_it_to_one_row() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "alpha\nbeta\ngamma\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(
        harness
            .send_keys(
                &mut app,
                "a comment long enough to wrap over several rows<C-s>"
            )
            .await?
    );
    let expanded = focused_plan_row_count(&app);
    assert!(expanded >= 1);

    assert!(harness.send_keys(&mut app, "<space>mRt").await?);
    assert_eq!(
        focused_plan_row_count(&app),
        1,
        "a collapsed thread should occupy exactly one summary row"
    );

    assert!(harness.send_keys(&mut app, "<space>mRt").await?);
    assert_eq!(
        focused_plan_row_count(&app),
        expanded,
        "toggle should restore"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_above_a_comment_moves_it_and_deleting_orphans_it() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "alpha\nbeta\ngamma\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    // Comment on line 2 ("beta"), then insert a line above it.
    assert!(harness.send_keys(&mut app, "jj").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about gamma<C-s>").await?);

    let anchored_line = |app: &Application| {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        doc.review_anchors[0].line(doc.text())
    };
    let before = anchored_line(&app);

    assert!(harness.send_keys(&mut app, "ggO").await?);
    assert!(harness.send_keys(&mut app, "inserted<esc>").await?);
    assert_eq!(
        anchored_line(&app),
        before + 1,
        "inserting a line above should push the comment down"
    );

    // Now delete the anchored line entirely.
    let line = anchored_line(&app);
    let goto = format!("{}gg", line + 1);
    assert!(harness.send_keys(&mut app, &goto).await?);
    assert!(harness.send_keys(&mut app, "xd").await?);

    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    assert!(
        doc.review_anchors[0].orphaned,
        "deleting the anchored line should orphan the thread, not lose it"
    );
    assert_eq!(
        app.editor.diff.reviews.len(),
        1,
        "an orphaned thread must still exist"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn remapped_comment_line_survives_save_and_reseed() -> anyhow::Result<()> {
    // Anchors track inserts, but thread.line used to stay at the original
    // number. Restart reseeds from that snapshot, so the box jumped back.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.txt", "one\ntwo\nthree\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("remap-save")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.txt");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    // Comment on line 1 ("two").
    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about two<C-s>").await?);
    assert_eq!(only_thread_line(&app), 1);

    assert!(harness.send_keys(&mut app, "ggO").await?);
    assert!(harness.send_keys(&mut app, "inserted<esc>").await?);

    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc_id = view.doc;
    let remapped = {
        let doc = app.editor.document(doc_id).unwrap();
        doc.review_anchors[0].line(doc.text())
    };
    assert_eq!(
        remapped, 2,
        "inserting a line above should push the comment down"
    );

    app.editor.save_reviews();
    assert_eq!(
        only_thread_line(&app),
        remapped as u32,
        "save must write the remapped line back into the store"
    );

    app.editor
        .document_mut(doc_id)
        .unwrap()
        .review_anchors
        .clear();
    app.editor.seed_review_anchors(doc_id);
    let reseeded = {
        let doc = app.editor.document(doc_id).unwrap();
        doc.review_anchors[0].line(doc.text())
    };
    assert_eq!(
        reseeded, remapped,
        "reseed must use the remapped stored line"
    );
    assert!(focused_plan_row_count(&app) > 0);

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn remapped_comment_line_survives_closing_the_document() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about two<C-s>").await?);

    assert!(harness.send_keys(&mut app, "ggO").await?);
    assert!(harness.send_keys(&mut app, "inserted<esc>").await?);

    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc_id = view.doc;
    let remapped = {
        let doc = app.editor.document(doc_id).unwrap();
        doc.review_anchors[0].line(doc.text())
    };
    assert_eq!(remapped, 2);

    assert!(
        app.editor.close_document(doc_id, true).is_ok(),
        "force-close should succeed"
    );
    assert_eq!(
        only_thread_line(&app),
        remapped as u32,
        "closing must write the remapped line back before anchors are dropped"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn reply_after_insert_composes_on_the_remapped_line() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about two<C-s>").await?);

    assert!(harness.send_keys(&mut app, "ggO").await?);
    assert!(harness.send_keys(&mut app, "inserted<esc>").await?);

    let remapped = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        doc.review_anchors[0].line(doc.text()) as u32
    };
    assert_eq!(remapped, 2);

    assert!(harness.send_keys(&mut app, "]C").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);

    let composing = app
        .editor
        .diff
        .reviews
        .composing
        .as_ref()
        .expect("reply should open a composing box");
    assert_eq!(
        composing.line, remapped,
        "the reply box must sit on the remapped line, not the stale stored line"
    );

    assert!(harness.send_keys(&mut app, "<esc>").await?);
    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_on_the_line_a_thread_moved_off_starts_its_own() -> anyhow::Result<()> {
    // Regression: the new comment was matched to the moved thread by its saved
    // line number, and replaced that thread's draft.
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    place_cursor(&mut app, 1);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about two<C-s>").await?);
    // Let the debounced save run now, as it would while the reviewer reads
    // on. Nothing after the edit below saves again, so the thread's saved
    // line stays where it was.
    harness
        .pump(&mut app, std::time::Duration::from_millis(800))
        .await;
    assert_eq!(only_thread_line(&app), 1);

    // Push "two" down a line, then comment on the line it was on.
    assert!(harness.send_keys(&mut app, "ggO").await?);
    assert!(harness.send_keys(&mut app, "inserted<esc>").await?);
    place_cursor(&mut app, 1);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about one<C-s>").await?);

    assert_eq!(thread_count(&app), 2, "the new comment is its own thread");
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    let mut on_lines: Vec<_> = app
        .editor
        .diff
        .reviews
        .iter()
        .map(|thread| {
            (
                thread.line_in(&doc.review_anchors, doc.text()),
                thread.draft.clone().unwrap_or_default(),
            )
        })
        .collect();
    on_lines.sort();
    assert_eq!(
        on_lines,
        [(1, "about one".to_string()), (2, "about two".to_string())]
    );
    assert_eq!(doc.review_anchors.len(), 2, "one anchor per thread");

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_comment_claims_the_branch_s_session() -> anyhow::Result<()> {
    // One conversation per branch: its name and uuid come from the branch
    // checked out, not from the file.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.txt", "one\ntwo\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("feature-x")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.txt");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(
        app.editor.diff.session.is_none(),
        "no session before commenting"
    );

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);

    let session = app
        .editor
        .diff
        .session
        .as_ref()
        .expect("first comment should claim a session");
    assert_eq!(session.name, "feature-x", "named for the branch");
    assert_eq!(session.branch.as_deref(), Some("feature-x"));
    assert_eq!(
        session.uuid,
        helix_view::review::session::derive_uuid(&session.worktree, "feature-x"),
        "derived from the worktree and branch"
    );
    let uuid = session.uuid.clone();

    // Switching by name gives a different conversation, deterministically.
    assert!(
        harness
            .send_keys(&mut app, ":review-session spike<ret>")
            .await?
    );
    let switched = app.editor.diff.session.as_ref().unwrap();
    assert_eq!(switched.name, "spike");
    assert_eq!(switched.branch, None, "a named conversation stays put");
    assert_ne!(switched.uuid, uuid);

    // And naming the branch resumes the original one, following checkouts
    // again.
    assert!(
        harness
            .send_keys(&mut app, ":review-session feature-x<ret>")
            .await?
    );
    let back = app.editor.diff.session.as_ref().unwrap();
    assert_eq!(back.uuid, uuid);
    assert_eq!(back.branch.as_deref(), Some("feature-x"));

    harness.close(&mut app).await?;
    remove_saved(&[&uuid]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn quitting_flushes_a_draft_before_the_debounce() -> anyhow::Result<()> {
    // Saves are debounced 500ms on a raw tokio task. Application::close used
    // not to write, so `:q` inside that window dropped a Ctrl-S draft.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.txt", "one\ntwo\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("flush-on-quit")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.txt");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "keep this draft<C-s>").await?);

    let uuid = app
        .editor
        .diff
        .session
        .as_ref()
        .expect("commenting must claim a session")
        .uuid
        .clone();
    let dir = helix_view::review::session::review_dir();
    let threads_path = dir.join(format!("{uuid}.threads.json"));
    assert!(
        !threads_path.exists(),
        "the test must close before the 500ms debounce writes"
    );

    // Do not wait for idle: that could outlast the debounce.
    let _ = app.close().await;

    let store = helix_view::review::ReviewStore::load_from(&dir, &uuid);
    assert_eq!(store.len(), 1, "close must flush the in-memory draft");
    assert_eq!(
        store.iter().next().unwrap().draft.as_deref(),
        Some("keep this draft")
    );

    let _ = std::fs::remove_file(threads_path);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn switching_review_sessions_isolates_their_stores() -> anyhow::Result<()> {
    // :review-session used to keep the in-memory threads and only change the
    // UUID, so the next save wrote them over the conversation just switched to.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.txt", "one\ntwo\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("feature-x")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.txt");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    assert_eq!(thread_count(&app), 1);
    assert_eq!(only_thread_draft(&app), Some("why?"));

    assert!(
        harness
            .send_keys(&mut app, ":review-session spike<ret>")
            .await?
    );
    assert_eq!(
        thread_count(&app),
        0,
        "switching must not keep the previous conversation's threads"
    );
    assert_eq!(focused_plan_row_count(&app), 0);
    {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        assert!(
            doc.review_anchors.is_empty(),
            "anchors belong to the previous conversation"
        );
    }

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "spike note<C-s>").await?);
    assert_eq!(thread_count(&app), 1);
    assert_eq!(only_thread_draft(&app), Some("spike note"));

    assert!(
        harness
            .send_keys(&mut app, ":review-session feature-x<ret>")
            .await?
    );
    assert_eq!(thread_count(&app), 1);
    assert_eq!(
        only_thread_draft(&app),
        Some("why?"),
        "the original conversation must come back, not spike's threads"
    );
    assert!(focused_plan_row_count(&app) > 0);

    assert!(
        harness
            .send_keys(&mut app, ":review-session spike<ret>")
            .await?
    );
    assert_eq!(thread_count(&app), 1);
    assert_eq!(only_thread_draft(&app), Some("spike note"));

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn review_agent_config_sets_the_default_and_allows_session_overrides() -> anyhow::Result<()> {
    use helix_view::review::agent::ReviewAgentKind;

    let mut config = test_config();
    config.editor.review_agent = ReviewAgentKind::Codex;
    let mut app = AppBuilder::new().with_config(config).build()?;
    let mut harness = AppTestHarness::new();

    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Codex);
    assert!(app.editor.diff.agent.is_none());
    assert!(harness.send_keys(&mut app, ":review-session<ret>").await?);
    assert!(app.editor.get_status().unwrap().0.contains("agent codex"));

    assert!(
        harness
            .send_keys(&mut app, ":review-session grok<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Grok);
    assert_eq!(app.editor.config().review_agent, ReviewAgentKind::Codex);

    app.editor.diff.agent = Some(Box::new(FakeAgent::default()));
    assert!(
        harness
            .send_keys(&mut app, ":set-option cursorline true<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Grok);
    assert!(app.editor.diff.agent.is_some());

    assert!(
        harness
            .send_keys(&mut app, ":set-option review-agent agy<ret>")
            .await?
    );
    assert_eq!(app.editor.config().review_agent, ReviewAgentKind::Agy);
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Agy);
    assert!(app.editor.diff.agent.is_none());

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn review_session_picks_the_agent_without_renaming() -> anyhow::Result<()> {
    use helix_view::review::agent::ReviewAgentKind;

    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.txt", "one\ntwo\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("feature-x")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.txt");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    assert_eq!(app.editor.diff.session.as_ref().unwrap().name, "feature-x");
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Claude);

    assert!(
        harness
            .send_keys(&mut app, ":review-session grok<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.session.as_ref().unwrap().name, "feature-x");
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Grok);

    assert!(
        harness
            .send_keys(&mut app, ":review-session spike claude<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.session.as_ref().unwrap().name, "spike");
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Claude);

    assert!(
        harness
            .send_keys(&mut app, ":review-session agy<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.session.as_ref().unwrap().name, "spike");
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Agy);

    assert!(
        harness
            .send_keys(&mut app, ":review-session work agy<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.session.as_ref().unwrap().name, "work");
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Agy);

    assert!(
        harness
            .send_keys(&mut app, ":review-session codex<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.session.as_ref().unwrap().name, "work");
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Codex);

    assert!(
        harness
            .send_keys(&mut app, ":review-session codex spike<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.session.as_ref().unwrap().name, "spike");
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Codex);

    assert!(
        harness
            .send_keys(&mut app, ":review-session work codex<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.session.as_ref().unwrap().name, "work");
    assert_eq!(app.editor.diff.agent_kind, ReviewAgentKind::Codex);

    harness.close(&mut app).await?;
    Ok(())
}

/// Records what it was asked, and answers on demand, so the send path can be
/// exercised without spawning a real agent.
#[derive(Debug, Default, Clone)]
struct FakeAgent {
    /// `(thread, prompt, agent session)`.
    sent: std::sync::Arc<std::sync::Mutex<Vec<(helix_view::review::ThreadId, String, String)>>>,
}

impl helix_view::review::agent::ReviewAgent for FakeAgent {
    fn send(
        &mut self,
        thread: helix_view::review::ThreadId,
        session: String,
        prompt: String,
    ) -> anyhow::Result<()> {
        self.sent.lock().unwrap().push((thread, prompt, session));
        Ok(())
    }
    fn shutdown(&mut self) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_send_quotes_each_comment_s_own_file() -> anyhow::Result<()> {
    // Regression: the prompt used to be composed from the focused document, so
    // a batch spanning several files attributed every comment to whichever one
    // happened to be on screen.
    let repo = GitRepoFixture::new()?;
    repo.write_file("alpha.rs", "fn alpha_one() {}\nfn alpha_two() {}\n")?;
    repo.write_file("beta.rs", "fn beta_one() {}\nfn beta_two() {}\n")?;
    repo.commit_all("initial")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let alpha = repo.file("alpha.rs");
    let beta = repo.file("beta.rs");

    let mut app = AppBuilder::new().with_file(&alpha, None).build()?;
    let mut harness = AppTestHarness::new();

    // A comment in alpha.rs, then another in beta.rs.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about alpha<C-s>").await?);
    let open_beta = format!(":open {}<ret>", beta.display());
    assert!(harness.send_keys(&mut app, &open_beta).await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about beta<C-s>").await?);

    assert_eq!(app.editor.diff.reviews.pending_count(), 2);

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRS").await?);

    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 2, "both drafts should be sent");
    assert_eq!(app.editor.diff.reviews.pending_count(), 0);

    let alpha_prompt = sent
        .iter()
        .find(|(_, prompt, _)| prompt.contains("about alpha"))
        .expect("alpha comment was sent");
    let beta_prompt = sent
        .iter()
        .find(|(_, prompt, _)| prompt.contains("about beta"))
        .expect("beta comment was sent");

    assert!(
        alpha_prompt.1.contains("alpha.rs") && !alpha_prompt.1.contains("beta.rs"),
        "alpha's comment must quote alpha.rs:\n{}",
        alpha_prompt.1
    );
    assert!(
        beta_prompt.1.contains("beta.rs") && !beta_prompt.1.contains("alpha.rs"),
        "beta's comment must quote beta.rs:\n{}",
        beta_prompt.1
    );
    // The quoted context must come from the right file too, not just the path.
    assert!(alpha_prompt.1.contains("alpha_one"), "{}", alpha_prompt.1);
    assert!(beta_prompt.1.contains("beta_one"), "{}", beta_prompt.1);
    assert_ne!(
        alpha_prompt.2, beta_prompt.2,
        "each comment has its own agent conversation"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_says_when_its_file_is_outside_the_project() -> anyhow::Result<()> {
    // The agent answers every comment from the project. A file anywhere else
    // is named by its full path and marked as being there for reference.
    let repo = GitRepoFixture::new()?;
    repo.write_file("inside.rs", "fn inside() {}\n")?;
    repo.commit_all("initial")?;
    let notes = tempfile::NamedTempFile::new()?;
    std::fs::write(notes.path(), "fn outside() {}\n")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let inside = repo.file("inside.rs");
    let mut app = AppBuilder::new().with_file(&inside, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about inside<C-s>").await?);
    let open = format!(":open {}<ret>", notes.path().display());
    assert!(harness.send_keys(&mut app, &open).await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about outside<C-s>").await?);
    let temporary: Vec<bool> = app
        .editor
        .diff
        .reviews
        .iter()
        .map(|t| t.temporary)
        .collect();
    assert_eq!(temporary, [false, true]);

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);

    let prompt = |text: &str| {
        sent.lock()
            .unwrap()
            .iter()
            .find(|(_, prompt, _)| prompt.contains(text))
            .map(|(_, prompt, _)| prompt.clone())
            .expect("sent")
    };
    let outside = prompt("about outside");
    assert!(outside.contains("outside the project"), "{outside}");
    let file = helix_stdx::path::canonicalize(notes.path());
    assert!(outside.contains(&file.display().to_string()), "{outside}");
    let inside = prompt("about inside");
    assert!(!inside.contains("outside the project"), "{inside}");
    assert_eq!(
        app.editor.diff.project.clone().flatten(),
        helix_vcs::DiffProviderRegistry::default().get_workdir(repo.path()),
        "the agent runs in the project"
    );

    let session = app.editor.diff.session.clone().expect("claimed");
    harness.close(&mut app).await?;
    remove_saved(&[&session.uuid]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn bracket_c_jumps_between_review_comments_across_buffers() -> anyhow::Result<()> {
    // ]C / [C walk every comment in the session. ]c stays inside one diff.
    let repo = GitRepoFixture::new()?;
    repo.write_file("alpha.rs", "fn alpha() {}\nfn alpha_two() {}\n")?;
    repo.write_file("beta.rs", "fn beta() {}\nfn beta_two() {}\n")?;
    repo.commit_all("initial")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let alpha = repo.file("alpha.rs");
    let beta = repo.file("beta.rs");

    let mut app = AppBuilder::new().with_file(&alpha, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about alpha<C-s>").await?);
    place_cursor(&mut app, 1);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about alpha two<C-s>").await?);

    let open_beta = format!(":open {}<ret>", beta.display());
    assert!(harness.send_keys(&mut app, &open_beta).await?);
    place_cursor(&mut app, 1);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about beta<C-s>").await?);
    assert_eq!(focused_file_name(&app), "beta.rs");
    assert_eq!(focused_cursor_line(&app), 1);

    assert!(harness.send_keys(&mut app, "[C").await?);
    assert_eq!(focused_file_name(&app), "alpha.rs");
    assert_eq!(focused_cursor_line(&app), 1);

    assert!(harness.send_keys(&mut app, "[C").await?);
    assert_eq!(focused_file_name(&app), "alpha.rs");
    assert_eq!(focused_cursor_line(&app), 0);

    // Past the first comment, [C wraps to the last one, in the other buffer.
    assert!(harness.send_keys(&mut app, "[C").await?);
    assert_eq!(focused_file_name(&app), "beta.rs");
    assert_eq!(focused_cursor_line(&app), 1);
    let status = app
        .editor
        .get_status()
        .map(|(text, _)| text.to_string())
        .unwrap_or_default();
    assert!(
        status.contains("beta.rs"),
        "status should name the buffer just opened: {status}"
    );

    assert!(harness.send_keys(&mut app, "]C").await?);
    assert_eq!(focused_file_name(&app), "alpha.rs");
    assert_eq!(focused_cursor_line(&app), 0);

    // A count steps across the file boundary.
    assert!(harness.send_keys(&mut app, "2]C").await?);
    assert_eq!(focused_file_name(&app), "beta.rs");
    assert_eq!(focused_cursor_line(&app), 1);

    // Close beta. The comment stays in the store; the next ]C reopens it.
    assert!(harness.send_keys(&mut app, "[C").await?);
    assert_eq!(focused_file_name(&app), "alpha.rs");
    assert_eq!(focused_cursor_line(&app), 1);
    assert!(harness.send_keys(&mut app, "]C").await?);
    assert_eq!(focused_file_name(&app), "beta.rs");
    assert!(harness.send_keys(&mut app, ":buffer-close<ret>").await?);
    assert_eq!(
        focused_file_name(&app),
        "alpha.rs",
        "closing beta returns to the previous buffer"
    );
    assert!(harness.send_keys(&mut app, "]C").await?);
    assert_eq!(focused_file_name(&app), "beta.rs");
    assert_eq!(focused_cursor_line(&app), 1);

    harness.close(&mut app).await?;
    Ok(())
}

/// `Space-m-R D` removes the whole thread at once, where `d` on a focused box
/// takes one entry at a time.
#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn space_m_r_d_deletes_the_whole_thread() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\n")?;
    let (mut app, mut harness, id) = app_with_reply(file.path(), "because").await?;
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().entry_count(), 2);

    assert!(harness.send_keys(&mut app, "]C<space>mRD").await?);
    assert!(app.editor.diff.reviews.get(id).is_none());
    assert_eq!(app.editor.diff.reviews.focused, None);
    let view = app.editor.tree.get(app.editor.tree.focus);
    assert!(app
        .editor
        .document(view.doc)
        .unwrap()
        .review_anchors
        .is_empty());

    harness.close(&mut app).await?;
    Ok(())
}

/// `Space-m-R j` lists this file's threads and opens on the one the cursor is
/// on, so `Enter` straight away stays put and moving in the list starts from
/// there.
#[tokio::test(flavor = "multi_thread")]
async fn the_comment_picker_starts_on_the_current_thread() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;
    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about one<C-s>").await?);
    place_cursor(&mut app, 2);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about three<C-s>").await?);
    let three = app.editor.diff.reviews.focused;

    // Stop on the second box, then open the picker and take what it offers.
    place_cursor(&mut app, 0);
    assert!(harness.send_keys(&mut app, "]C").await?);
    assert_eq!(focused_cursor_line(&app), 2);
    // Separate sends: the picker settles its starting row when it is drawn,
    // as it always is before a person can press anything.
    assert!(harness.send_keys(&mut app, "<space>mRj").await?);
    assert!(harness.send_keys(&mut app, "<ret>").await?);
    assert_eq!(
        focused_cursor_line(&app),
        2,
        "the current thread was not picked out"
    );

    // One down from there wraps to the first thread, and lands on its box.
    assert!(harness.send_keys(&mut app, "<space>mRj").await?);
    assert!(harness.send_keys(&mut app, "<down><ret>").await?);
    assert_eq!(focused_cursor_line(&app), 0);
    let one = app.editor.diff.reviews.focused;
    assert!(one.is_some());
    assert_ne!(one, three);

    harness.close(&mut app).await?;
    Ok(())
}

/// `Space-m-R J` lists every comment in the conversation and opens the file a
/// picked one is in.
#[tokio::test(flavor = "multi_thread")]
async fn the_all_comments_picker_opens_another_file() -> anyhow::Result<()> {
    let repo = GitRepoFixture::new()?;
    repo.write_file("alpha.rs", "fn alpha() {}\n")?;
    repo.write_file("beta.rs", "fn beta() {}\nfn beta_two() {}\n")?;
    repo.commit_all("initial")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let alpha = repo.file("alpha.rs");
    let beta = repo.file("beta.rs");

    let mut app = AppBuilder::new().with_file(&beta, None).build()?;
    let mut harness = AppTestHarness::new();
    place_cursor(&mut app, 1);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "zebra question<C-s>").await?);

    let open_alpha = format!(":open {}<ret>", alpha.display());
    assert!(harness.send_keys(&mut app, &open_alpha).await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about alpha<C-s>").await?);

    // This file's picker only knows about this file.
    assert!(harness.send_keys(&mut app, "<space>mRjzebra<ret>").await?);
    assert_eq!(focused_file_name(&app), "alpha.rs");

    assert!(harness.send_keys(&mut app, "<space>mRJzebra<ret>").await?);
    assert_eq!(focused_file_name(&app), "beta.rs");
    assert_eq!(focused_cursor_line(&app), 1);
    assert!(app.editor.diff.reviews.focused.is_some());

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn bracket_c_leaves_a_diff_to_reach_a_comment_in_another_file() -> anyhow::Result<()> {
    // A single-pane diff reuses the view. Switching its document in place would
    // leave the diff describing a file it no longer shows, so ]C has to close it.
    let repo = GitRepoFixture::new()?;
    repo.write_file("alpha.rs", "fn alpha() {}\n")?;
    repo.write_file("beta.rs", "fn beta() {}\n")?;
    repo.commit_all("initial")?;
    repo.write_file("alpha.rs", "fn alpha() { changed }\n")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let alpha = repo.file("alpha.rs");
    let beta = repo.file("beta.rs");
    let mut app = AppBuilder::new().with_file(&alpha, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about alpha<C-s>").await?);
    let open_beta = format!(":open {}<ret>", beta.display());
    assert!(harness.send_keys(&mut app, &open_beta).await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "about beta<C-s>").await?);

    assert!(harness.send_keys(&mut app, "[C").await?);
    assert_eq!(focused_file_name(&app), "alpha.rs");

    assert!(harness.send_keys(&mut app, "<space>g").await?);
    assert!(harness.wait_for_idle(&mut app).await?);
    assert!(harness.send_keys(&mut app, "<ret>").await?);
    assert_eq!(
        app.editor.diff.views.len(),
        1,
        "the changed-file picker should open a diff"
    );

    assert!(harness.send_keys(&mut app, "]C").await?);
    assert_eq!(focused_file_name(&app), "beta.rs");
    assert_eq!(focused_cursor_line(&app), 0);
    assert!(
        app.editor.diff.views.is_empty(),
        "moving to another file must close the diff"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_lands_on_the_thread_that_asked() -> anyhow::Result<()> {
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\n")?;
    repo.commit_all("initial")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);

    let id = sent.lock().unwrap()[0].0;
    use helix_view::review::agent::AgentEvent;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Started(id));
    assert!(app.editor.diff.reviews.get(id).unwrap().awaiting);

    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Chunk(id, "because ".into()));
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "because it is".into()));

    let thread = app.editor.diff.reviews.get(id).unwrap();
    assert!(!thread.awaiting);
    assert_eq!(thread.entry_count(), 2);
    assert_eq!(thread.entry(1).unwrap().text, "because it is");

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_grows_through_replies_and_can_be_navigated() -> anyhow::Result<()> {
    use helix_view::review::agent::AgentEvent;

    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\n")?;
    repo.commit_all("initial")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    // Question, answer.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why this?<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let id = sent.lock().unwrap()[0].0;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "because X".into()));

    // Replying on the same line must extend the thread, not open a new one.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(
        harness
            .send_keys(&mut app, "but what about Y?<C-s>")
            .await?
    );
    assert_eq!(
        app.editor.diff.reviews.len(),
        1,
        "a reply must extend the thread, not start another"
    );

    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let second = sent.lock().unwrap()[1].clone();
    assert_eq!(second.0, id, "the follow-up belongs to the same thread");
    assert!(
        second.1.contains("follow-up"),
        "a follow-up should not resend the whole context: {}",
        second.1
    );
    assert_eq!(
        sent.lock().unwrap()[0].2,
        second.2,
        "a follow-up resumes the conversation the first send created"
    );
    assert_eq!(
        app.editor
            .diff
            .reviews
            .get(id)
            .unwrap()
            .agent_session
            .as_deref(),
        Some(second.2.as_str())
    );

    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "Y is handled".into()));

    // you, agent, you, agent
    let thread = app.editor.diff.reviews.get(id).unwrap();
    assert_eq!(thread.entry_count(), 4);
    assert_eq!(thread.view_index(), 3, "the newest entry is shown");
    assert_eq!(thread.entry(3).unwrap().text, "Y is handled");

    // And the history is navigable, once the box has been stopped on: walking
    // a thread is an action on the box, not on being near it.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(app.editor.diff.reviews.focused.is_some());
    assert!(harness.send_keys(&mut app, "<C-left>").await?);
    assert!(harness.send_keys(&mut app, "<C-left>").await?);
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().view_index(), 1);
    assert_eq!(
        app.editor
            .diff
            .reviews
            .get(id)
            .unwrap()
            .entry(1)
            .unwrap()
            .text,
        "because X"
    );
    assert!(harness.send_keys(&mut app, "<C-right>").await?);
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().view_index(), 2);

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_follow_up_sent_mid_reply_waits_for_the_reply_to_land() -> anyhow::Result<()> {
    // Regression: the follow-up went out at once, the first reply was written
    // under it, and the second reply then arrived as one entry per chunk.
    use helix_view::review::agent::AgentEvent;

    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\n")?;
    repo.commit_all("initial")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why this?<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let (id, _, session) = sent.lock().unwrap()[0].clone();
    helix_term::review_agent::apply_event(
        &mut app.editor,
        &session,
        AgentEvent::Chunk(id, "because ".into()),
    );

    // Reply and send while the answer is still streaming.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "and Y?<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    assert_eq!(sent.lock().unwrap().len(), 1, "the follow-up must wait");
    assert_eq!(app.editor.diff.reviews.pending_count(), 1);
    let status = app
        .editor
        .get_status()
        .map(|(text, _)| text.to_string())
        .unwrap_or_default();
    assert!(status.contains("still arriving"), "{status}");

    helix_term::review_agent::apply_event(
        &mut app.editor,
        &session,
        AgentEvent::Chunk(id, "X".into()),
    );
    helix_term::review_agent::apply_event(
        &mut app.editor,
        &session,
        AgentEvent::Completed(id, "because X".into()),
    );

    {
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 2, "the follow-up goes out once the reply lands");
        assert!(sent[1].1.contains("and Y?"), "{}", sent[1].1);
        assert_eq!(sent[1].2, session, "into the same conversation");
    }
    let thread = app.editor.diff.reviews.get(id).unwrap();
    assert!(thread.awaiting, "the follow-up is now the turn in flight");
    let texts: Vec<_> = (0..thread.entry_count())
        .map(|index| thread.entry(index).unwrap().text.to_string())
        .collect();
    assert_eq!(texts, ["why this?", "because X", "and Y?"]);

    // The second reply streams into one entry of its own.
    for chunk in ["Y ", "is ", "fine"] {
        helix_term::review_agent::apply_event(
            &mut app.editor,
            &session,
            AgentEvent::Chunk(id, chunk.into()),
        );
    }
    helix_term::review_agent::apply_event(
        &mut app.editor,
        &session,
        AgentEvent::Completed(id, "Y is fine".into()),
    );
    let thread = app.editor.diff.reviews.get(id).unwrap();
    assert_eq!(thread.entry_count(), 4);
    assert_eq!(thread.entry(3).unwrap().text, "Y is fine");
    assert_eq!(sent.lock().unwrap().len(), 2, "nothing else was queued");

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_left_walks_the_thread_while_the_comment_box_is_open() -> anyhow::Result<()> {
    use helix_view::review::agent::AgentEvent;

    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\n")?;
    repo.commit_all("initial")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let id = sent.lock().unwrap()[0].0;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "because".into()));
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().view_index(), 1);

    // Open a reply. Ctrl-left must walk the thread, not move the caret in the box.
    assert!(harness.send_keys(&mut app, "c").await?);
    assert!(app.editor.diff.reviews.composing.is_some());
    // Only the input at first: a one-line reply should not sit on a tall answer.
    let input_only = focused_plan_row_count(&app);
    assert!(harness.send_keys(&mut app, "<C-left>").await?);
    assert_eq!(
        app.editor.diff.reviews.get(id).unwrap().view_index(),
        0,
        "Ctrl-left while composing should show the previous entry"
    );
    assert!(
        focused_plan_row_count(&app) > input_only,
        "the entry stepped to should be drawn under the input"
    );

    assert!(harness.send_keys(&mut app, "<esc>").await?);
    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_outside_the_project_lasts_for_the_session() -> anyhow::Result<()> {
    // A file outside the project can be commented on like any other, but the
    // comment is not kept on the project's branch. Regression: a comment
    // outside the repository filled the store, so claiming the session skipped
    // loading it, and the next save replaced the saved conversation with what
    // was in memory.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("keep-saved-threads")?;
    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");

    let uuid = {
        let mut app = AppBuilder::new().with_file(&path, None).build()?;
        let mut harness = AppTestHarness::new();
        assert!(harness.send_keys(&mut app, "<space>mRc").await?);
        assert!(harness.send_keys(&mut app, "saved earlier<C-s>").await?);
        let uuid = app.editor.diff.session.as_ref().unwrap().uuid.clone();
        app.editor.save_reviews();
        harness.close(&mut app).await?;
        uuid
    };

    let notes = tempfile::NamedTempFile::new()?;
    std::fs::write(notes.path(), "a note\n")?;
    let mut app = AppBuilder::new().with_file(notes.path(), None).build()?;
    let mut harness = AppTestHarness::new();
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "outside<C-s>").await?);
    assert!(
        app.editor.diff.session.is_none(),
        "a comment outside the project claims nothing"
    );
    assert_eq!(
        app.editor.diff.reviews.len(),
        2,
        "the branch's threads are shown whichever file opened first"
    );

    let open = format!(":open {}<ret>", path.display());
    assert!(harness.send_keys(&mut app, &open).await?);
    place_cursor(&mut app, 1);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "new here<C-s>").await?);
    assert_eq!(
        app.editor.diff.session.as_ref().map(|s| s.uuid.clone()),
        Some(uuid.clone())
    );
    app.editor.save_reviews();

    let drafts = |store: &helix_view::review::ReviewStore| {
        let mut drafts: Vec<String> = store.iter().filter_map(|t| t.draft.clone()).collect();
        drafts.sort();
        drafts
    };
    assert_eq!(
        drafts(&app.editor.diff.reviews),
        ["new here", "outside", "saved earlier"]
    );
    let dir = helix_view::review::session::review_dir();
    let on_disk = helix_view::review::ReviewStore::load_from(&dir, &uuid);
    assert_eq!(
        drafts(&on_disk),
        ["new here", "saved earlier"],
        "the saved conversation survives the next save, without the comment \
         from outside"
    );

    // Reopening the file must not anchor the saved thread twice.
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    assert_eq!(doc.review_anchors.len(), 2);

    harness.close(&mut app).await?;
    let _ = std::fs::remove_file(dir.join(format!("{uuid}.threads.json")));
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn threads_shown_on_open_give_way_if_another_editor_claims_them() -> anyhow::Result<()> {
    // The saved conversation is shown before this editor owns it. If another
    // editor claims it first, this one comments into its own `#2`
    // conversation, and the other editor's threads must not come along.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("claimed-elsewhere")?;
    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");

    let uuid = {
        let mut app = AppBuilder::new().with_file(&path, None).build()?;
        let mut harness = AppTestHarness::new();
        assert!(harness.send_keys(&mut app, "<space>mRc").await?);
        assert!(harness.send_keys(&mut app, "theirs<C-s>").await?);
        let uuid = app.editor.diff.session.as_ref().unwrap().uuid.clone();
        app.editor.save_reviews();
        harness.close(&mut app).await?;
        uuid
    };

    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();
    assert_eq!(app.editor.diff.reviews.len(), 1, "shown on open");

    // Another editor, standing in as PID 1, claims it now.
    let dir = helix_view::review::session::review_dir();
    let claim = dir.join(format!("{uuid}.json"));
    let owner = helix_view::review::session::Ownership {
        pid: 1,
        proc_start: None,
        started_at: 0,
        name: "claimed-elsewhere".into(),
        worktree: repo.path().to_string_lossy().into_owned(),
    };
    std::fs::write(&claim, serde_json::to_string(&owner)?)?;

    place_cursor(&mut app, 1);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "mine<C-s>").await?);
    let _ = std::fs::remove_file(&claim);

    let session = app.editor.diff.session.clone().expect("claimed");
    assert_eq!(session.name, "claimed-elsewhere#2");
    let drafts: Vec<_> = app
        .editor
        .diff
        .reviews
        .iter()
        .filter_map(|thread| thread.draft.clone())
        .collect();
    assert_eq!(drafts, ["mine"], "the other editor's thread is gone");
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    assert_eq!(doc.review_anchors.len(), 1, "and so is its anchor");

    harness.close(&mut app).await?;
    let _ = std::fs::remove_file(dir.join(format!("{uuid}.threads.json")));
    let _ = std::fs::remove_file(dir.join(format!("{}.threads.json", session.uuid)));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_comes_back_after_a_restart() -> anyhow::Result<()> {
    use helix_view::review::agent::AgentEvent;

    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\nfn three() {}\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("persist-me")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");

    let uuid = {
        let mut app = AppBuilder::new().with_file(&path, None).build()?;
        let mut harness = AppTestHarness::new();

        let fake = FakeAgent::default();
        let sent = fake.sent.clone();
        app.editor.diff.agent = Some(Box::new(fake));

        // An answered thread, and a draft that was never sent.
        assert!(harness.send_keys(&mut app, "<space>mRc").await?);
        assert!(harness.send_keys(&mut app, "why one?<C-s>").await?);
        assert!(harness.send_keys(&mut app, "<space>mRS").await?);
        let id = sent.lock().unwrap()[0].0;
        app.editor
            .diff
            .reviews
            .apply_agent_event(AgentEvent::Completed(id, "because one".into()));

        assert!(harness.send_keys(&mut app, "jj").await?);
        assert!(harness.send_keys(&mut app, "<space>mRc").await?);
        assert!(harness.send_keys(&mut app, "never sent<C-s>").await?);

        let uuid = app.editor.diff.session.as_ref().unwrap().uuid.clone();
        // The write is debounced in normal use; force it rather than sleeping.
        app.editor.save_reviews();
        harness.close(&mut app).await?;
        uuid
    };

    // A fresh editor in the same worktree: same derived uuid, same conversation.
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    // Opening the file is enough to bring the threads back. Regression: they
    // stayed hidden until a comment claimed the session.
    assert_eq!(app.editor.diff.reviews.len(), 2, "shown before commenting");
    assert!(
        app.editor.diff.session.is_none(),
        "opening a file claims nothing"
    );
    {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        assert_eq!(doc.review_anchors.len(), 2, "and they track edits");
    }

    // Commenting claims that same conversation, without loading it twice.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "<esc>").await?);

    assert_eq!(
        app.editor.diff.session.as_ref().map(|s| s.uuid.clone()),
        Some(uuid.clone()),
        "the same worktree must derive the same conversation"
    );
    assert_eq!(
        app.editor.diff.reviews.len(),
        2,
        "both threads should come back"
    );
    assert_eq!(
        app.editor.diff.reviews.pending_count(),
        1,
        "the unsent draft is the thing most worth not losing"
    );
    assert!(
        app.editor
            .diff
            .reviews
            .iter()
            .any(|thread| thread.entry(1).is_some_and(|e| e.text == "because one")),
        "the agent's answer should come back too"
    );
    assert!(!app.editor.diff.reviews.any_awaiting());

    // Reloaded threads must be anchored, or they would stop tracking edits.
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    assert_eq!(
        doc.review_anchors.len(),
        2,
        "reloaded threads must be re-anchored in the open document"
    );

    // Commenting on a reloaded thread's line must edit it, not open a second
    // one on top. This used to look for a thread before claiming the session,
    // so on a fresh editor the store was still empty and the existing draft was
    // invisible.
    assert!(harness.send_keys(&mut app, "]c").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "still editing<C-s>").await?);
    assert_eq!(
        app.editor.diff.reviews.len(),
        2,
        "commenting on a reloaded thread must extend it, not duplicate it"
    );

    harness.close(&mut app).await?;

    let dir = helix_view::review::session::review_dir();
    let _ = std::fs::remove_file(dir.join(format!("{uuid}.threads.json")));
    Ok(())
}

/// The line the focused document's anchor puts `id` on, if it has one.
fn anchored_line(app: &Application, id: ThreadId) -> Option<usize> {
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    doc.review_anchors
        .iter()
        .find(|anchor| anchor.thread == id)
        .map(|anchor| anchor.line(doc.text()))
}

fn remove_saved(uuids: &[&str]) {
    let dir = helix_view::review::session::review_dir();
    for uuid in uuids {
        let _ = std::fs::remove_file(dir.join(format!("{uuid}.threads.json")));
    }
}

/// The drafts saved in a conversation, sorted.
fn saved_drafts(uuid: &str) -> Vec<String> {
    let dir = helix_view::review::session::review_dir();
    let mut drafts: Vec<String> = helix_view::review::ReviewStore::load_from(&dir, uuid)
        .iter()
        .filter_map(|thread| thread.draft.clone())
        .collect();
    drafts.sort();
    drafts
}

/// Threads anchored in `doc`, by id.
fn anchored_threads(app: &Application, doc: helix_view::DocumentId) -> Vec<ThreadId> {
    let mut ids: Vec<_> = app
        .editor
        .document(doc)
        .unwrap()
        .review_anchors
        .iter()
        .map(|anchor| anchor.thread)
        .collect();
    ids.sort();
    ids
}

/// The thread whose draft is `text`.
fn thread_drafted(app: &Application, text: &str) -> ThreadId {
    app.editor
        .diff
        .reviews
        .iter()
        .find(|thread| thread.draft.as_deref() == Some(text))
        .unwrap_or_else(|| panic!("no thread drafted {text:?}"))
        .id
}

/// Leave a comment on `line` of the focused pane. Pumps rather than waiting
/// for idle, which a split diff's differ can keep from ever arriving.
async fn comment_on(
    app: &mut Application,
    harness: &mut AppTestHarness,
    line: usize,
    text: &str,
) -> anyhow::Result<ThreadId> {
    place_cursor(app, line);
    let pause = std::time::Duration::from_millis(300);
    harness.send_keys_pumping(app, "<space>mRc", pause).await?;
    harness
        .send_keys_pumping(app, &format!("{text}<C-s>"), pause)
        .await?;
    Ok(thread_drafted(app, text))
}

/// The two panes of the focused split diff, as `(base, working)` view and
/// document ids.
fn split_panes(
    app: &Application,
) -> (
    (helix_view::ViewId, helix_view::DocumentId),
    (helix_view::ViewId, helix_view::DocumentId),
) {
    let state = &app.editor.diff.views[&app.editor.tree.focus];
    assert_ne!(state.base_view_id, state.working_view_id, "a split diff");
    (
        (state.base_view_id, state.base_doc_id),
        (state.working_view_id, state.working_doc_id),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn each_revision_of_a_file_shows_only_its_own_threads() -> anyhow::Result<()> {
    // Threads used to be kept by diff pane, so a comment on the left of one
    // diff was drawn on the left of the next, whatever that pane showed.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\nfn three() {}\n")?;
    repo.commit_all("first")?;
    let first = repo.rev_parse("HEAD")?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two(x) {}\nfn three() {}\n")?;
    repo.commit_all("second")?;
    let second = repo.rev_parse("HEAD")?;
    repo.write_file(
        "tracked.rs",
        "fn one() {}\nfn two(x, y) {}\nfn three() {}\n",
    )?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();
    let pump = std::time::Duration::from_millis(400);

    // A range diff: both panes are snapshots, each of its own commit.
    app.editor
        .open_diff_view_range(&path, &first, Some(&second), Some(true))?;
    harness.pump(&mut app, pump).await;
    let ((left_view, _), (right_view, _)) = split_panes(&app);
    app.editor.focus(left_view);
    assert_eq!(focused_review_rev(&app), ReviewRev::Commit(first.clone()));
    let on_first = comment_on(&mut app, &mut harness, 1, "on first").await?;
    app.editor.focus(right_view);
    assert_eq!(focused_review_rev(&app), ReviewRev::Commit(second.clone()));
    let on_second = comment_on(&mut app, &mut harness, 1, "on second").await?;
    assert!(
        app.editor.diff.session.is_none(),
        "comments on commits claim nothing"
    );
    assert!(app.editor.close_diff_view(app.editor.tree.focus));

    // The file on disk is neither commit.
    assert_eq!(focused_review_rev(&app), ReviewRev::Worktree);
    assert_eq!(focused_plan_row_count(&app), 0, "no commit's threads here");
    let on_disk = comment_on(&mut app, &mut harness, 1, "on disk").await?;
    let session = app.editor.diff.session.clone().expect("claimed");
    assert_eq!(
        thread_count(&app),
        3,
        "one line, three revisions, three threads"
    );

    // `second` is now the left pane of another diff, and its thread follows
    // it there. The right pane is the file on disk.
    app.editor.open_diff_view(&path, &second, Some(true))?;
    harness.pump(&mut app, pump).await;
    let ((_, base_doc), (_, working_doc)) = split_panes(&app);
    assert_eq!(anchored_threads(&app, base_doc), [on_second]);
    assert_eq!(anchored_threads(&app, working_doc), [on_disk]);
    assert!(app.editor.close_diff_view(app.editor.tree.focus));

    // However the revision is spelled, it is the commit it names.
    app.editor.open_diff_view(&path, &first[..8], Some(true))?;
    harness.pump(&mut app, pump).await;
    let ((_, base_doc), _) = split_panes(&app);
    assert_eq!(anchored_threads(&app, base_doc), [on_first]);

    // Only the file on disk's thread is kept.
    app.editor.save_reviews();
    assert_eq!(saved_drafts(&session.uuid), ["on disk"]);

    let _ = app.close().await;
    remove_saved(&[&session.uuid]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_swaps_in_the_branch_s_conversation() -> anyhow::Result<()> {
    // Each branch has its own conversation, swapped in at a checkout. Before
    // the reload, so the one left is saved at the lines it was on rather than
    // carried onto the other branch's text. A comment on a commit is no
    // branch's, and stays.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("left")?;
    let left = repo.rev_parse("HEAD")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();
    let pump = std::time::Duration::from_millis(400);

    comment_on(&mut app, &mut harness, 3, "about d").await?;
    app.editor.open_diff_view(&path, "HEAD", Some(true))?;
    harness.pump(&mut app, pump).await;
    let ((base_view, _), _) = split_panes(&app);
    app.editor.focus(base_view);
    let about_left = comment_on(&mut app, &mut harness, 0, "about left's a").await?;
    assert!(app.editor.close_diff_view(app.editor.tree.focus));
    let session = app.editor.diff.session.clone().expect("claimed");
    assert_eq!(session.name, "left");

    // Another branch, with two lines added above `d`, checked out outside the
    // editor. The pause keeps the checkout out of the clock tick the buffer's
    // mtime was read in, which would hide that the file changed.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    repo.checkout_new_branch("right")?;
    repo.write_file(
        "tracked.rs",
        "fn x() {}\nfn y() {}\nfn a() {}\nfn b() {}\nfn c() {}\nfn d() {}\n",
    )?;
    repo.commit_all("add x and y")?;

    assert!(harness.send_keys(&mut app, ":reload-all<ret>").await?);
    assert!(app.editor.diff.session.is_none(), "left's is put away");
    assert_eq!(
        app.editor
            .shown_review_conversation()
            .and_then(|shown| shown.branch.clone())
            .as_deref(),
        Some("right")
    );
    let ids: Vec<ThreadId> = app.editor.diff.reviews.iter().map(|t| t.id).collect();
    assert_eq!(ids, [about_left], "only the commit's thread stays");
    assert_eq!(saved_drafts(&session.uuid), ["about d"]);
    let saved_line = |uuid: &str| {
        let dir = helix_view::review::session::review_dir();
        helix_view::review::ReviewStore::load_from(&dir, uuid)
            .iter()
            .next()
            .map(|thread| thread.line)
    };
    assert_eq!(
        saved_line(&session.uuid),
        Some(3),
        "saved before the reload"
    );

    // Back on `left`, its conversation comes back, anchored once the file is
    // reloaded onto left's text.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    repo.git(&["checkout", "left"])?;
    assert!(harness.send_keys(&mut app, ":reload-all<ret>").await?);
    let about_d = thread_drafted(&app, "about d");
    assert_eq!(anchored_line(&app, about_d), Some(3));
    assert_eq!(thread_count(&app), 2);

    app.editor.open_diff_view(&path, &left, Some(true))?;
    harness.pump(&mut app, pump).await;
    let ((_, base_doc), _) = split_panes(&app);
    assert_eq!(anchored_threads(&app, base_doc), [about_left]);

    let _ = app.close().await;
    remove_saved(&[&session.uuid]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_leaves_the_file_s_threads_on_the_file() -> anyhow::Result<()> {
    // Comments on the dirty file are about the file on disk. Committing names
    // its text, but nothing is copied onto that commit: they stay on the file,
    // and the new commit's snapshot has none.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\n")?;
    repo.commit_all("initial")?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two(x) {}\n")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    let dirty = comment_on(&mut app, &mut harness, 1, "about the change").await?;
    repo.commit_all("commit it")?;
    let committed = repo.rev_parse("HEAD")?;
    assert!(harness.send_keys(&mut app, ":reload<ret>").await?);

    assert_eq!(only_thread_rev(&app), ReviewRev::Worktree);
    assert!(focused_plan_row_count(&app) > 0, "still on the file");

    app.editor.open_diff_view(&path, "HEAD", Some(true))?;
    harness
        .pump(&mut app, std::time::Duration::from_millis(400))
        .await;
    let ((base_view, base_doc), (_, working_doc)) = split_panes(&app);
    app.editor.focus(base_view);
    assert_eq!(focused_review_rev(&app), ReviewRev::Commit(committed));
    assert!(
        anchored_threads(&app, base_doc).is_empty(),
        "the same text under a new name is a different snapshot"
    );
    assert_eq!(anchored_threads(&app, working_doc), [dirty]);

    let session = app.editor.diff.session.clone().expect("claimed");
    let _ = app.close().await;
    remove_saved(&[&session.uuid]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stash_moves_the_file_s_threads_with_its_text() -> anyhow::Result<()> {
    // A stash replaces the file's text, like any change made outside the
    // editor. The threads stay on the file: one on a line HEAD also has sits
    // on it, one on a line only the stash had is orphaned. None of them are
    // put on the stash's commit.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\n")?;
    repo.commit_all("initial")?;
    repo.write_file("tracked.rs", "fn one() {}\nfn stashed() {}\nfn two() {}\n")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    let kept = comment_on(&mut app, &mut harness, 2, "about two").await?;
    let lost = comment_on(&mut app, &mut harness, 1, "about stashed").await?;

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    repo.git(&["stash"])?;
    let stash = repo.rev_parse("stash@{0}")?;
    assert!(harness.send_keys(&mut app, ":reload<ret>").await?);

    assert_eq!(thread_count(&app), 2, "a stash deletes nothing");
    assert!(app
        .editor
        .diff
        .reviews
        .iter()
        .all(|thread| thread.rev == ReviewRev::Worktree));
    let file = helix_stdx::path::canonicalize(&path);
    assert_eq!(
        app.editor
            .diff
            .reviews
            .for_snapshot(&file, &ReviewRev::Commit(stash))
            .count(),
        0,
        "nothing is kept under the stash's commit"
    );
    assert_eq!(
        anchored_line(&app, kept),
        Some(1),
        "follows fn two up a line"
    );
    let orphaned = |id: ThreadId| {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        doc.review_anchors
            .iter()
            .find(|anchor| anchor.thread == id)
            .is_some_and(|anchor| anchor.orphaned)
    };
    assert!(orphaned(lost), "its line went into the stash");
    assert!(!orphaned(kept));

    let session = app.editor.diff.session.clone().expect("claimed");
    harness.close(&mut app).await?;
    remove_saved(&[&session.uuid]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_detached_head_shows_no_conversation_and_a_named_one_stays_put() -> anyhow::Result<()> {
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("feature")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "keep me<C-s>").await?);
    let feature = app.editor.diff.session.clone().expect("claimed");

    // Detached, there is no branch to keep comments on: the branch's are put
    // away, and a comment made now lasts for the session.
    repo.git(&["checkout", "--detach"])?;
    assert!(harness.send_keys(&mut app, ":reload-all<ret>").await?);
    assert!(app.editor.shown_review_conversation().is_none());
    assert_eq!(thread_count(&app), 0);
    place_cursor(&mut app, 1);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "passing thought<C-s>").await?);
    assert!(app.editor.diff.session.is_none());
    assert!(app.editor.diff.reviews.iter().all(|t| t.temporary));

    // Back on the branch, its conversation returns beside the temporary one.
    repo.git(&["checkout", "feature"])?;
    assert!(harness.send_keys(&mut app, ":reload-all<ret>").await?);
    assert_eq!(thread_count(&app), 2);
    thread_drafted(&app, "keep me");

    // A named conversation holds only its own threads, whatever is checked
    // out, until the branch's is asked for back.
    assert!(
        harness
            .send_keys(&mut app, ":review-session spike<ret>")
            .await?
    );
    let spike = app.editor.diff.session.clone().expect("named");
    let drafts = |app: &Application| -> Vec<String> {
        app.editor
            .diff
            .reviews
            .iter()
            .filter_map(|t| t.draft.clone())
            .collect()
    };
    assert_eq!(drafts(&app), ["passing thought"]);
    repo.checkout_new_branch("other")?;
    assert!(harness.send_keys(&mut app, ":reload-all<ret>").await?);
    assert_eq!(app.editor.diff.session.as_ref(), Some(&spike));
    assert_eq!(drafts(&app), ["passing thought"]);

    repo.git(&["checkout", "feature"])?;
    assert!(
        harness
            .send_keys(&mut app, ":review-session feature<ret>")
            .await?
    );
    assert_eq!(app.editor.diff.session.as_ref(), Some(&feature));
    let mut drafts = drafts(&app);
    drafts.sort();
    assert_eq!(drafts, ["keep me", "passing thought"]);

    harness.close(&mut app).await?;
    remove_saved(&[&feature.uuid, &spike.uuid]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_worktree_s_conversation_moves_into_the_branch_s() -> anyhow::Result<()> {
    // For a while a worktree had one conversation, begun as a copy of the
    // branch's own. Loading the branch's brings the worktree's threads on the
    // working tree over once, replacing the old copies; the commit's are left.
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "fn one() {}\nfn two() {}\nfn three() {}\n")?;
    repo.commit_all("initial")?;
    repo.checkout_new_branch("legacy")?;
    let head = repo.rev_parse("HEAD")?;
    let path = repo.file("tracked.rs");

    let worktree = helix_vcs::DiffProviderRegistry::default()
        .get_workdir(&path)
        .expect("a worktree");
    let dir = helix_view::review::session::review_dir();
    let branch = helix_view::review::session::derive_uuid(&worktree, "legacy");
    let old = helix_view::review::session::derive_uuid(
        &worktree,
        helix_view::review::session::LEGACY_WORKTREE_STORE,
    );
    let file = helix_stdx::path::canonicalize(&path);
    let thread = |id: u32, side: (&str, &str), line: u32, draft: &str| {
        serde_json::json!({
            "id": id,
            "file": file,
            side.0: side.1,
            "line": line,
            "messages": [],
            "draft": draft,
            "collapsed": false,
            "orphaned": false,
        })
    };
    std::fs::create_dir_all(&dir)?;
    // The branch's, as it was saved before threads named a revision.
    std::fs::write(
        dir.join(format!("{branch}.threads.json")),
        serde_json::json!({
            "threads": [
                thread(1, ("side", "working"), 0, "copied"),
                thread(2, ("side", "base"), 0, "on base"),
            ],
            "next_id": 3,
        })
        .to_string(),
    )?;
    // The worktree's: the copy moved down a line, and more came after it.
    std::fs::write(
        dir.join(format!("{old}.threads.json")),
        serde_json::json!({
            "threads": [
                thread(1, ("rev", "worktree"), 1, "copied"),
                thread(3, ("rev", head.as_str()), 0, "on the commit"),
                thread(4, ("rev", "worktree"), 2, "added later"),
            ],
            "next_id": 5,
        })
        .to_string(),
    )?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let app = AppBuilder::new().with_file(&path, None).build()?;
    let mut shown: Vec<(String, u32)> = app
        .editor
        .diff
        .reviews
        .iter()
        .map(|thread| (thread.draft.clone().unwrap_or_default(), thread.line))
        .collect();
    shown.sort();
    assert_eq!(
        shown,
        [("added later".into(), 2), ("copied".into(), 1)],
        "the working tree's, once each, at the worktree's lines"
    );
    assert_eq!(saved_drafts(&branch), ["added later", "copied"]);
    assert!(
        !dir.join(format!("{old}.threads.json")).exists(),
        "the worktree's is moved aside, so this happens once"
    );
    assert!(dir.join(format!("{old}.threads.json.adopted")).exists());
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    assert_eq!(doc.review_anchors.len(), 2);

    let mut app = app;
    let _ = app.close().await;
    remove_saved(&[&branch]);
    let _ = std::fs::remove_file(dir.join(format!("{old}.threads.json.adopted")));
    Ok(())
}

/// Exercises the real `claude` child: spawning it, the flags it is given, and
/// the parsing of its actual output.
///
/// Ignored by default — it needs the CLI installed, credentials and the
/// network, and it costs tokens. Run it deliberately:
///
/// ```sh
/// HELIX_DISABLE_AUTO_GRAMMAR_BUILD=1 cargo test --features integration \
///     --profile integration --workspace --test integration \
///     -- --ignored --nocapture answers_for_real
/// ```
///
/// This is the one seam the other tests cannot cover: every event shape is
/// parsed from a live process rather than from a fixture written by hand.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "spawns a real agent: needs the CLI, credentials, network and tokens"]
async fn the_agent_answers_for_real() -> anyhow::Result<()> {
    let repo = GitRepoFixture::new()?;
    repo.write_file("src.rs", "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n")?;
    repo.commit_all("initial")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("src.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    // Ask something only answerable by reading the file, so a wrong answer
    // means the context Helix composed never arrived.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(
        harness
            .send_keys(
                &mut app,
                "Reply with only the name of the function on this line.<C-s>"
            )
            .await?
    );
    assert_eq!(app.editor.diff.reviews.pending_count(), 1);

    // Not `send_keys`: sending starts the spinner, and an animation means the
    // editor never goes idle, which is what `send_keys` waits for.
    harness
        .send_keys_pumping(
            &mut app,
            "<space>mRS",
            std::time::Duration::from_millis(500),
        )
        .await?;
    assert!(
        app.editor.diff.agent.is_some(),
        "sending should have spawned an agent"
    );

    let id = app.editor.diff.reviews.iter().next().unwrap().id;

    // Pump the event loop until the reply lands. Jobs dispatched by the reader
    // are applied here, which is what makes this exercise the real path.
    //
    // `wait_for_idle` cannot be used: under the integration feature the idle
    // timer is reset after every event, and the spinner's redraw ticker means
    // events never stop while a reply is in flight, so it would never return.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let mut answer = None;
    while std::time::Instant::now() < deadline {
        harness
            .pump(&mut app, std::time::Duration::from_millis(300))
            .await;
        let thread = app.editor.diff.reviews.get(id).unwrap();
        if !thread.awaiting && thread.entry_count() >= 2 {
            answer = thread.entry(1).map(|entry| entry.text.to_string());
            break;
        }
    }

    let answer = answer.expect("the agent never replied within the deadline");
    println!("agent replied: {answer:?}");
    assert!(
        answer.to_lowercase().contains("beta"),
        "the agent should have seen the line Helix quoted, got: {answer:?}"
    );

    // The conversation is on disk, so a restart would bring it back.
    let uuid = app.editor.diff.session.as_ref().unwrap().uuid.clone();
    app.editor.save_reviews();
    let dir = helix_view::review::session::review_dir();
    assert!(dir.join(format!("{uuid}.threads.json")).exists());

    harness.close(&mut app).await?;
    let _ = std::fs::remove_file(dir.join(format!("{uuid}.threads.json")));
    let _ = std::fs::remove_file(dir.join(format!("{uuid}.started")));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn c_replies_on_a_thread_and_still_changes_elsewhere() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "alpha\nbeta\ngamma\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    // No thread here yet, so `c` must behave exactly as it always has.
    assert!(harness.send_keys(&mut app, "c").await?);
    assert!(harness.send_keys(&mut app, "X<esc>").await?);
    let text = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor.document(view.doc).unwrap().text().to_string()
    };
    assert!(
        text.starts_with('X'),
        "c must still change the selection off a thread, got {text:?}"
    );
    assert_eq!(app.editor.diff.reviews.len(), 0);

    // Now put a thread on the line and try again.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    assert_eq!(app.editor.diff.reviews.len(), 1);
    let before = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor.document(view.doc).unwrap().text().to_string()
    };

    assert!(harness.send_keys(&mut app, "c").await?);
    assert!(harness.send_keys(&mut app, "a reply<C-s>").await?);

    let after = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor.document(view.doc).unwrap().text().to_string()
    };
    assert_eq!(before, after, "c on a thread must not edit the buffer");
    assert_eq!(
        app.editor.diff.reviews.len(),
        1,
        "c on a thread replies to it rather than starting another"
    );
    let thread = app.editor.diff.reviews.iter().next().unwrap();
    assert_eq!(
        thread.draft.as_deref(),
        Some("why?a reply"),
        "c reopens the saved draft, so further typing continues it"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn vertical_motion_stops_on_a_comment_box() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\nfour\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let line = |app: &Application| {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        doc.selection(view.id)
            .primary()
            .cursor_line(doc.text().slice(..))
    };

    // Comment on line 2 (index 1).
    assert!(harness.send_keys(&mut app, "j").await?);
    assert_eq!(line(&app), 1);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    assert_eq!(line(&app), 1);

    // First `j` stops on the box: the cursor stays put and the box takes focus.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert_eq!(line(&app), 1, "the first press should stop on the box");
    assert!(app.editor.diff.reviews.focused.is_some());

    // The second carries on, and focus is dropped.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert_eq!(line(&app), 2);
    assert!(app.editor.diff.reviews.focused.is_none());

    // Coming back up lands on the line with its box focused.
    assert!(harness.send_keys(&mut app, "k").await?);
    assert_eq!(line(&app), 1);
    assert!(
        app.editor.diff.reviews.focused.is_some(),
        "going up should stop on the box too"
    );

    // Above the box is its own code line, then the preceding line.
    assert!(harness.send_keys(&mut app, "k").await?);
    assert_eq!(line(&app), 1);
    assert!(app.editor.diff.reviews.focused.is_none());
    assert!(harness.send_keys(&mut app, "k").await?);
    assert_eq!(line(&app), 0);
    assert!(app.editor.diff.reviews.focused.is_none());

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_count_travels_without_stopping_at_boxes() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\nfour\nfive\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    assert!(harness.send_keys(&mut app, "gg").await?);

    // `3j` should land three lines down, not be absorbed by the box on the way.
    assert!(harness.send_keys(&mut app, "3j").await?);
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    assert_eq!(
        doc.selection(view.id)
            .primary()
            .cursor_line(doc.text().slice(..)),
        3,
        "a count should travel rather than stop at every box"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn replying_from_an_older_entry_rewinds_the_thread() -> anyhow::Result<()> {
    use helix_view::review::agent::AgentEvent;

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    // Build four entries: you, agent, you, agent.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "first<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let id = sent.lock().unwrap()[0].0;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "answer one".into()));
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "second<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "answer two".into()));
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().entry_count(), 4);

    // Stop on the box, then walk back to entry 2 of 4.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(harness.send_keys(&mut app, "<C-left>").await?);
    assert!(harness.send_keys(&mut app, "<C-left>").await?);
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().view_index(), 1);

    // `c` from there continues the conversation from that point.
    assert!(harness.send_keys(&mut app, "c").await?);
    assert!(harness.send_keys(&mut app, "different tack<C-s>").await?);

    let thread = app.editor.diff.reviews.get(id).unwrap();
    assert_eq!(
        thread.entry_count(),
        3,
        "the two entries after the one being replied to should be gone"
    );
    assert_eq!(thread.entry(0).unwrap().text, "first");
    assert_eq!(thread.entry(1).unwrap().text, "answer one");
    assert_eq!(thread.entry(2).unwrap().text, "different tack");
    assert!(
        thread.rewound,
        "the agent still holds the dropped replies and has to be told"
    );

    // And the agent is told, once.
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let last = sent.lock().unwrap().last().unwrap().1.clone();
    assert!(
        last.contains("removed part of this thread"),
        "the follow-up should say the thread was edited: {last}"
    );
    assert!(!app.editor.diff.reviews.get(id).unwrap().rewound);

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn pasting_into_the_comment_box_does_not_edit_the_buffer() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let before = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor.document(view.doc).unwrap().text().to_string()
    };

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    // A paste that is ignored by the box lands in the document instead.
    harness.paste(&mut app, "pasted line\nsecond line").await?;
    assert!(harness.send_keys(&mut app, "<C-s>").await?);

    let after = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor.document(view.doc).unwrap().text().to_string()
    };
    assert_eq!(
        before, after,
        "a paste into the box must not reach the buffer"
    );

    let thread = app.editor.diff.reviews.iter().next().expect("a thread");
    assert_eq!(
        thread.draft.as_deref(),
        Some("pasted line\nsecond line"),
        "the pasted text should be the comment, newlines included"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn a_tall_reply_scrolls_with_its_cursor_instead_of_the_code_anchor() -> anyhow::Result<()> {
    let file = temp_file_with_contents("one\ntwo\nthree\n")?;
    let (mut app, mut harness, id) = app_with_reply(file.path(), &numbered_reply(200)).await?;
    let view = app.editor.tree.get(app.editor.tree.focus);
    assert!(focused_plan_row_count(&app) > view.inner_height());
    harness.send_keys(&mut app, "j150j").await?;
    let cursor = app.editor.diff.reviews.get(id).unwrap().cursor;
    assert_eq!(cursor, 150);
    assert!(app
        .editor
        .diff
        .reviews
        .hits
        .borrow()
        .iter()
        .any(|hit| hit.thread == id && hit.body == Some(cursor)));
    let offset = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor.document(view.doc).unwrap().view_offset(view.id)
    };
    assert!(offset.vertical_offset > 0);
    harness.send_keys(&mut app, "k").await?;
    let view = app.editor.tree.get(app.editor.tree.focus);
    assert_eq!(
        app.editor.document(view.doc).unwrap().view_offset(view.id),
        offset,
        "moving inside the visible reply must not return to its code anchor"
    );
    harness.send_keys(&mut app, "<C-left>").await?;
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 0);
    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn clicking_below_a_box_lands_on_the_line_clicked() -> anyhow::Result<()> {
    // Rows held for a box are part of the layout. Reserving them for drawing
    // but not for the coordinate maths puts everything below a box out by the
    // box's height -- a click lands that many lines too far down.
    use helix_view::review::agent::AgentEvent;
    use termina::event::{MouseButton, MouseEventKind};

    let file = tempfile::NamedTempFile::new()?;
    let text: String = (0..20).map(|n| format!("line {n}\n")).collect();
    std::fs::write(file.path(), &text)?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    // A thread on the first line, with a reply tall enough that ignoring its
    // rows could not be mistaken for a rounding error.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-S-s>").await?);
    let id = sent.lock().unwrap()[0].0;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "alpha\nbeta\ngamma".into()));
    assert!(harness.send_keys(&mut app, "<esc>").await?);

    // The painter is the authority on where the box ended: the first document
    // line after it is drawn on the row below its last.
    let (last_box_row, column) = {
        let hits = app.editor.diff.reviews.hits.borrow();
        let last = hits
            .iter()
            .filter(|hit| hit.thread == id)
            .max_by_key(|hit| hit.row)
            .expect("the box should have been painted");
        (last.row, last.x + 2)
    };

    // Line 0 carries the box, so the row after it is line 1 and the next is 2.
    harness
        .mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            last_box_row + 2,
            column,
        )
        .await?;

    let line = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        doc.selection(view.id)
            .primary()
            .cursor_line(doc.text().slice(..))
    };
    assert_eq!(line, 2, "the click should land on the line it was over");

    harness.close(&mut app).await?;
    Ok(())
}

/// An app with one thread on the first line whose agent reply is `reply`.
#[cfg(not(windows))]
async fn app_with_reply(
    file: &std::path::Path,
    reply: &str,
) -> anyhow::Result<(Application, AppTestHarness, ThreadId)> {
    use helix_view::review::agent::AgentEvent;

    let mut app = AppBuilder::new().with_file(file, None).build()?;
    let mut harness = AppTestHarness::new();
    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-S-s>").await?);
    let id = sent.lock().unwrap()[0].0;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, reply.into()));
    assert!(harness.send_keys(&mut app, "<esc>").await?);
    Ok((app, harness, id))
}

/// Where a box row was painted, as `(row, x)` of its hit.
#[cfg(not(windows))]
fn painted(app: &Application, id: ThreadId, body: Option<usize>) -> (u16, u16) {
    let hits = app.editor.diff.reviews.hits.borrow();
    let hit = hits
        .iter()
        .find(|hit| hit.thread == id && hit.body == body)
        .unwrap_or_else(|| panic!("no painted row for {body:?}"));
    (hit.row, hit.x)
}

#[cfg(not(windows))]
fn focused_path_and_line(app: &Application) -> (Option<std::path::PathBuf>, usize) {
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    let line = doc
        .selection(view.id)
        .primary()
        .cursor_line(doc.text().slice(..));
    (doc.path().cloned(), line)
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn gf_on_a_reply_opens_the_path_at_its_line() -> anyhow::Result<()> {
    use termina::event::{MouseButton, MouseEventKind};

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\n")?;
    let target = tempfile::NamedTempFile::new()?;
    let lines: String = (0..20).map(|n| format!("target {n}\n")).collect();
    std::fs::write(target.path(), lines)?;
    let target_path = helix_stdx::path::canonicalize(target.path());

    let reply = format!("{}:7", target_path.display());
    let (mut app, mut harness, id) = app_with_reply(file.path(), &reply).await?;

    // Point the in-box cursor into the path, then `gf` as on any text.
    let (row, x) = painted(&app, id, Some(0));
    harness
        .mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            row,
            x + 3,
        )
        .await?;
    harness
        .mouse(&mut app, MouseEventKind::Up(MouseButton::Left), row, x + 3)
        .await?;
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor_col, 2);
    assert!(harness.send_keys(&mut app, "gf").await?);

    assert_eq!(
        focused_path_and_line(&app),
        (Some(target_path.clone()), 6),
        "`gf` should open the file at the line the reply names"
    );

    // Back where the review was, as after any jump.
    assert!(harness.send_keys(&mut app, "<C-o>").await?);
    let file_path = helix_stdx::path::canonicalize(file.path());
    assert_eq!(focused_path_and_line(&app).0, Some(file_path));

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn ctrl_click_on_a_reply_opens_the_path_under_the_pointer() -> anyhow::Result<()> {
    use termina::event::{Modifiers, MouseButton, MouseEventKind};

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\n")?;
    let target = tempfile::NamedTempFile::new()?;
    let lines: String = (0..20).map(|n| format!("target {n}\n")).collect();
    std::fs::write(target.path(), lines)?;
    let target_path = helix_stdx::path::canonicalize(target.path());

    let reply = format!("{}:12", target_path.display());
    let (mut app, mut harness, id) = app_with_reply(file.path(), &reply).await?;

    let (row, x) = painted(&app, id, Some(0));
    harness
        .mouse_with(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            row,
            x + 3,
            Modifiers::CONTROL,
        )
        .await?;
    harness
        .mouse(&mut app, MouseEventKind::Up(MouseButton::Left), row, x + 3)
        .await?;

    assert_eq!(focused_path_and_line(&app), (Some(target_path), 11));

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn clicking_the_conversation_id_copies_it_and_a_header_drag_selects_no_code(
) -> anyhow::Result<()> {
    use termina::event::{MouseButton, MouseEventKind};

    let file = tempfile::NamedTempFile::new()?;
    let text: String = (0..10).map(|n| format!("line {n}\n")).collect();
    std::fs::write(file.path(), &text)?;
    let (mut app, mut harness, id) = app_with_reply(file.path(), "alpha").await?;

    let session = "0f0e-conversation";
    app.editor.diff.reviews.get_mut(id).unwrap().agent_session = Some(session.into());
    // Draw again so the header carries the id.
    assert!(harness.send_keys(&mut app, "<esc>").await?);

    let (header_row, x) = painted(&app, id, None);
    let (start, _) = app
        .editor
        .diff
        .reviews
        .get(id)
        .unwrap()
        .header_id_cols()
        .expect("the id should fit in the header");
    let on_id = x + 1 + start as u16 + 2;
    harness
        .mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            header_row,
            on_id,
        )
        .await?;
    harness
        .mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            header_row,
            on_id,
        )
        .await?;

    let clipboard: Vec<String> = app
        .editor
        .registers
        .read('+', &app.editor)
        .map(|values| values.map(|value| value.to_string()).collect())
        .unwrap_or_default();
    assert_eq!(clipboard, vec![session.to_string()]);
    assert!(app.editor.diff.reviews.get(id).unwrap().id_marked);

    // A drag that starts on the header belongs to the box: the code under it
    // must not end up selected.
    let before = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor
            .document(view.doc)
            .unwrap()
            .selection(view.id)
            .clone()
    };
    harness
        .mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            header_row,
            x + 2,
        )
        .await?;
    assert!(
        !app.editor.diff.reviews.get(id).unwrap().id_marked,
        "the next press ends the mark"
    );
    harness
        .mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            header_row + 5,
            x + 4,
        )
        .await?;
    harness
        .mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            header_row + 5,
            x + 4,
        )
        .await?;
    let after = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor
            .document(view.doc)
            .unwrap()
            .selection(view.id)
            .clone()
    };
    assert_eq!(after, before);

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn part_of_a_reply_is_selected_with_the_mouse_and_copied() -> anyhow::Result<()> {
    use helix_view::review::agent::AgentEvent;
    use termina::event::{MouseButton, MouseEventKind};

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-S-s>").await?);
    let id = sent.lock().unwrap()[0].0;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "alpha\nbeta\ngamma".into()));
    assert!(harness.send_keys(&mut app, "<esc>").await?);

    // Where the rows actually landed is the renderer's answer, not the test's:
    // asking it is the same question the mouse asks.
    let row_of = |app: &Application, body: usize| -> (u16, u16) {
        let hits = app.editor.diff.reviews.hits.borrow();
        let hit = hits
            .iter()
            .find(|hit| hit.thread == id && hit.body == Some(body))
            .unwrap_or_else(|| panic!("no painted row for body line {body}"));
        (hit.row, hit.x + 2)
    };
    let (first_row, column) = row_of(&app, 0);
    let (second_row, _) = row_of(&app, 1);

    let width = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        view.inner_width(app.editor.document(view.doc).unwrap()) as usize
    };

    // A press alone points at the box without selecting anything in it.
    harness
        .mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            first_row,
            column,
        )
        .await?;
    assert_eq!(app.editor.diff.reviews.focused, Some(id));
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 0);
    assert_eq!(
        app.editor
            .diff
            .reviews
            .get(id)
            .unwrap()
            .selected_rows(width),
        None
    );

    // Dragging over a second row is what makes it a selection.
    harness
        .mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            second_row,
            column,
        )
        .await?;
    assert_eq!(
        app.editor
            .diff
            .reviews
            .get(id)
            .unwrap()
            .selected_rows(width),
        Some((0, 1))
    );
    harness
        .mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            second_row,
            column,
        )
        .await?;

    let clipboard = |app: &Application| -> Vec<String> {
        app.editor
            .registers
            .read('+', &app.editor)
            .map(|values| values.map(|value| value.to_string()).collect())
            .unwrap_or_default()
    };
    // Letting go is enough to copy, as selecting in a terminal is, and the
    // selection stays drawn so it is plain what was taken.
    assert_eq!(clipboard(&app), vec!["alpha\nbeta".to_string()]);
    assert_eq!(
        app.editor
            .diff
            .reviews
            .get(id)
            .unwrap()
            .selected_rows(width),
        Some((0, 1))
    );

    let before = app
        .editor
        .document(app.editor.tree.get(app.editor.tree.focus).doc)
        .unwrap()
        .text()
        .to_string();
    assert!(harness.send_keys(&mut app, "y").await?);
    assert_eq!(clipboard(&app), vec!["alpha\nbeta".to_string()]);
    assert!(
        app.editor.registers.read('"', &app.editor).is_none(),
        "`y` on a box must not also yank the document"
    );
    assert_eq!(
        app.editor
            .document(app.editor.tree.get(app.editor.tree.focus).doc)
            .unwrap()
            .text()
            .to_string(),
        before,
        "clicking a box must not move the text cursor into the code under it"
    );
    assert!(
        app.editor.diff.reviews.get(id).unwrap().select.is_none(),
        "the selection has served its purpose once it is copied"
    );

    // Nothing selected copies the whole entry, not nothing.
    assert!(harness.send_keys(&mut app, "y").await?);
    assert_eq!(clipboard(&app), vec!["alpha\nbeta\ngamma".to_string()]);

    // And off the thread's line `y` is still an ordinary yank. A count travels
    // straight through the box rather than stopping on it.
    assert!(harness.send_keys(&mut app, "2j").await?);
    assert!(harness.send_keys(&mut app, "y").await?);
    assert!(
        app.editor.registers.read('"', &app.editor).is_some(),
        "`y` away from a box should yank the document as it always did"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_box_takes_the_place_of_the_thread_it_is_replying_to() -> anyhow::Result<()> {
    use helix_view::review::agent::AgentEvent;

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let id = sent.lock().unwrap()[0].0;

    // A tall answer, so the difference is unmistakable.
    let long: String = (0..40)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, long));
    let with_answer = focused_plan_row_count(&app);
    assert!(with_answer > 5, "the answer should occupy real space");

    // Opening a reply replaces that space rather than stacking on top of it.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(app.editor.diff.reviews.composing.is_some());
    let while_composing = focused_plan_row_count(&app);
    assert!(
        while_composing < with_answer,
        "an open box should take the thread's place, not sit on top of it: \
         {while_composing} rows while composing vs {with_answer} before"
    );

    // Typing grows it, so the code below keeps its distance.
    assert!(harness.send_keys(&mut app, "a<ret>b").await?);
    assert!(focused_plan_row_count(&app) > while_composing);

    // Cancelling gives the thread its space back.
    assert!(harness.send_keys(&mut app, "<esc>").await?);
    assert!(app.editor.diff.reviews.composing.is_none());
    assert_eq!(focused_plan_row_count(&app), with_answer);

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn d_deletes_the_focused_entry_and_still_deletes_text_elsewhere() -> anyhow::Result<()> {
    use helix_view::review::agent::AgentEvent;

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let text_of = |app: &Application| {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor.document(view.doc).unwrap().text().to_string()
    };

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "first<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let id = sent.lock().unwrap()[0].0;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "answer".into()));
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "second<C-s>").await?);
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().entry_count(), 3);

    // Not focused: `d` must still delete text, as it always has.
    let before = text_of(&app);
    assert!(app.editor.diff.reviews.focused.is_none());
    assert!(harness.send_keys(&mut app, "d").await?);
    assert_ne!(text_of(&app), before, "d off a box must still delete text");
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().entry_count(), 3);

    // Focused, looking at the middle entry: that one goes, the others stay.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(app.editor.diff.reviews.focused.is_some());
    assert!(harness.send_keys(&mut app, "<C-left>").await?);
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().view_index(), 1);

    let text_before = text_of(&app);
    assert!(harness.send_keys(&mut app, "d").await?);
    assert_eq!(
        text_of(&app),
        text_before,
        "d on a box must not touch the buffer"
    );

    let thread = app.editor.diff.reviews.get(id).unwrap();
    assert_eq!(thread.entry_count(), 2, "only the viewed entry should go");
    assert_eq!(thread.entry(0).unwrap().text, "first");
    assert_eq!(thread.entry(1).unwrap().text, "second");
    assert!(
        thread.rewound,
        "the agent still holds the removed turn and has to be told"
    );

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_a_draft_only_thread_does_not_leave_a_ghost() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    assert_eq!(thread_count(&app), 1);
    let id = app.editor.diff.reviews.iter().next().unwrap().id;

    // Stop on the box so `d` deletes the entry rather than the buffer.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(app.editor.diff.reviews.focused.is_some());
    assert!(harness.send_keys(&mut app, "d").await?);

    assert_eq!(
        thread_count(&app),
        0,
        "a draft-only thread should be removed, not left empty"
    );
    assert_eq!(
        focused_plan_row_count(&app),
        0,
        "no ghost box should remain"
    );
    let view = app.editor.tree.get(app.editor.tree.focus);
    let doc = app.editor.document(view.doc).unwrap();
    assert!(
        doc.review_anchors.is_empty(),
        "the deleted thread's anchor should go with it"
    );

    // `c` on the same line must not reopen a reply on the ghost.
    assert!(harness.send_keys(&mut app, "c").await?);
    assert!(
        app.editor.diff.reviews.composing.is_none(),
        "c should change the buffer, not reply to a deleted draft"
    );
    assert!(harness.send_keys(&mut app, "<esc>").await?);
    assert_eq!(thread_count(&app), 0);

    // A new comment on the line is a new thread, not the old id.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "fresh<C-s>").await?);
    assert_eq!(thread_count(&app), 1);
    let thread = app.editor.diff.reviews.iter().next().unwrap();
    assert_ne!(thread.id, id, "must not reuse the deleted thread");
    assert_eq!(thread.draft.as_deref(), Some("fresh"));
    assert!(thread.messages.is_empty());

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn review_boxes_can_be_hidden_and_shown() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let text_of = |app: &Application| {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor.document(view.doc).unwrap().text().to_string()
    };

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    let shown = focused_plan_row_count(&app);
    assert!(shown > 0);

    // Hidden: nothing is drawn.
    assert!(harness.send_keys(&mut app, "<space>mRh").await?);
    assert!(app.editor.diff.reviews.hidden);
    assert_eq!(
        focused_plan_row_count(&app),
        0,
        "a hidden box must not be drawn"
    );
    assert_eq!(
        app.editor.diff.reviews.len(),
        1,
        "hiding must not touch the conversation"
    );

    // And the keys that act on boxes fall back to what they normally do.
    let before = text_of(&app);
    assert!(harness.send_keys(&mut app, "d").await?);
    assert_ne!(
        text_of(&app),
        before,
        "d should delete text while boxes are hidden"
    );
    assert_eq!(
        app.editor
            .diff
            .reviews
            .get(ThreadId(0))
            .unwrap()
            .entry_count(),
        1
    );

    // Shown again, unchanged.
    assert!(harness.send_keys(&mut app, "<space>mRh").await?);
    assert!(!app.editor.diff.reviews.hidden);
    assert_eq!(focused_plan_row_count(&app), shown);

    // Commenting while hidden brings them back, since it is asking to see them.
    assert!(harness.send_keys(&mut app, "<space>mRh").await?);
    assert!(app.editor.diff.reviews.hidden);
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(!app.editor.diff.reviews.hidden);
    assert!(harness.send_keys(&mut app, "<esc>").await?);

    harness.close(&mut app).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_replies_render_as_markdown_and_can_still_be_deleted() -> anyhow::Result<()> {
    use helix_view::annotations::rows::{CommentRowKind, VirtualRow};
    use helix_view::review::agent::AgentEvent;

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;

    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();

    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "see **this**<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let id = sent.lock().unwrap()[0].0;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(
            id,
            "**bold** and `code`\n\n- alpha\n- beta\n".into(),
        ));

    let body = |app: &Application, kind: CommentRowKind| -> Vec<String> {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        let theme = &app.editor.theme;
        let loader = app.editor.syn_loader.clone();
        let mut layout = |text: &str, width: usize| {
            helix_term::ui::layout_agent_markdown(text, width, theme, loader.clone())
        };
        let plan = view
            .virtual_row_plan(
                doc,
                &app.editor.diff.views,
                &app.editor.documents,
                &app.editor.tree,
                &app.editor.diff.reviews,
                None,
                Some(&mut layout),
            )
            .expect("the thread should occupy rows");
        let line = doc
            .selection(view.id)
            .primary()
            .cursor_line(doc.text().slice(..));
        plan.rows_at(line)
            .iter()
            .filter_map(|row| match row {
                VirtualRow::Comment {
                    kind: row_kind,
                    text,
                    body: Some(_),
                    ..
                } if *row_kind == kind => Some(text.clone()),
                _ => None,
            })
            .collect()
    };

    let agent = body(&app, CommentRowKind::Agent);
    let joined = agent.join("\n");
    assert!(joined.contains("bold"), "rendered reply: {agent:?}");
    assert!(
        !joined.contains("**"),
        "source markers should be gone: {agent:?}"
    );
    assert!(joined.contains("code"), "rendered reply: {agent:?}");
    assert!(
        !joined.contains('`'),
        "source markers should be gone: {agent:?}"
    );
    assert!(
        agent
            .iter()
            .any(|line| line.contains('•') && line.contains("alpha")),
        "list item should be a bullet: {agent:?}"
    );
    // The reply on screen is not a rewrite of what the agent sent.
    assert_eq!(
        app.editor.diff.reviews.get(id).unwrap().messages[1].text,
        "**bold** and `code`\n\n- alpha\n- beta\n"
    );

    // The user's own comment stays source text.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert!(harness.send_keys(&mut app, "<C-left>").await?);
    let user = body(&app, CommentRowKind::User);
    assert!(
        user.iter().any(|line| line.contains("**this**")),
        "a user comment is not rendered: {user:?}"
    );

    // Back on the agent reply, `d` removes it and leaves the comment.
    assert!(harness.send_keys(&mut app, "<C-right>").await?);
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().view_index(), 1);
    assert!(harness.send_keys(&mut app, "d").await?);
    let thread = app.editor.diff.reviews.get(id).unwrap();
    assert_eq!(thread.entry_count(), 1);
    assert_eq!(thread.entry(0).unwrap().text, "see **this**");
    assert!(thread
        .messages
        .iter()
        .all(|message| message.role != helix_view::review::Role::Agent));

    harness.close(&mut app).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn codex_replies_stay_on_their_thread_and_resume_it() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    let _cwd = CwdGuard::enter(dir.path()).await?;
    let fake = dir.path().join("codex");
    std::fs::write(
        &fake,
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time, uuid

args = sys.argv[1:]
prompt = sys.stdin.read()
log = pathlib.Path(__file__).with_name('turns.jsonl')
previous = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
resuming = args[:2] == ['exec', 'resume']
session = args[-2] if resuming else str(uuid.uuid4())
if resuming and session not in [turn['session'] for turn in previous]:
    raise SystemExit('unknown conversation')
answer = 'Follow-up answer' if resuming else ('First answer' if not previous else 'Second answer')
with log.open('a') as out:
    out.write(json.dumps({'args': args, 'prompt': prompt, 'session': session, 'cwd': os.getcwd()}) + '\n')

def emit(value):
    print(json.dumps(value), flush=True)

emit({'type': 'thread.started', 'thread_id': session})
emit({'type': 'turn.started'})
emit({'type': 'item.completed', 'item': {'id': 'tool', 'type': 'command_execution', 'aggregated_output': 'tool output'}})
emit({'type': 'item.updated', 'item': {'id': 'answer', 'type': 'agent_message', 'text': answer[:5]}})
emit({'type': 'item.updated', 'item': {'id': 'answer', 'type': 'agent_message', 'text': answer}})
emit({'type': 'item.completed', 'item': {'id': 'answer', 'type': 'agent_message', 'text': answer}})
emit({'type': 'turn.completed', 'usage': {'input_tokens': 10, 'output_tokens': 5}})
if not previous:
    release = pathlib.Path(__file__).with_name('release-first')
    deadline = time.monotonic() + 5
    while not release.exists() and time.monotonic() < deadline:
        time.sleep(0.01)
"#,
    )?;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))?;

    struct RestorePath(String);
    impl Drop for RestorePath {
        fn drop(&mut self) {
            std::env::set_var("PATH", &self.0);
        }
    }
    let path = RestorePath(std::env::var("PATH").unwrap_or_default());
    std::env::set_var("PATH", format!("{}:{}", dir.path().display(), path.0));
    let file = dir.path().join("code.txt");
    std::fs::write(&file, "one\ntwo\nthree\n")?;
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    let mut harness = AppTestHarness::new();
    harness
        .send_keys(&mut app, ":review-session codex<ret>")
        .await?;

    for keys in [
        "<space>mRcFirst question<C-S-s>",
        "2G<space>mRcSecond question<C-S-s>",
    ] {
        harness
            .send_keys_pumping(&mut app, keys, std::time::Duration::from_millis(200))
            .await?;
        for _ in 0..40 {
            if !app.editor.diff.reviews.any_awaiting() {
                break;
            }
            harness
                .pump(&mut app, std::time::Duration::from_millis(50))
                .await;
        }
        assert!(
            !app.editor.diff.reviews.any_awaiting(),
            "the child did not finish"
        );
    }

    // The first reply is complete, but its process still has stdout open.
    // Its generated Codex ID must stay reserved until that process exits.
    harness
        .send_keys_pumping(
            &mut app,
            "1Gcfollow up<C-S-s>",
            std::time::Duration::from_millis(200),
        )
        .await?;
    assert_eq!(
        std::fs::read_to_string(dir.path().join("turns.jsonl"))?
            .lines()
            .count(),
        2
    );
    std::fs::write(dir.path().join("release-first"), "release")?;
    for _ in 0..40 {
        if !app.editor.diff.reviews.any_awaiting() {
            break;
        }
        harness
            .pump(&mut app, std::time::Duration::from_millis(50))
            .await;
    }
    assert!(!app.editor.diff.reviews.any_awaiting());

    let first = app
        .editor
        .diff
        .reviews
        .iter()
        .find(|thread| thread.line == 0)
        .unwrap();
    let second = app
        .editor
        .diff
        .reviews
        .iter()
        .find(|thread| thread.line == 1)
        .unwrap();
    assert_eq!(
        first
            .messages
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        [
            "First question",
            "First answer",
            "follow up",
            "Follow-up answer"
        ]
    );
    assert_eq!(second.messages.last().unwrap().text, "Second answer");
    assert_ne!(first.agent_session, second.agent_session);

    let turns: Vec<serde_json::Value> = std::fs::read_to_string(dir.path().join("turns.jsonl"))?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0]["session"].as_str(), first.agent_session.as_deref());
    assert_eq!(
        turns[1]["session"].as_str(),
        second.agent_session.as_deref()
    );
    let args: Vec<_> = turns[2]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(&args[..2], ["exec", "resume"]);
    assert_eq!(
        args[args.len() - 2],
        first.agent_session.as_deref().unwrap()
    );
    assert_eq!(args.last(), Some(&"-"));
    for turn in &turns {
        assert!(turn["args"]
            .as_array()
            .unwrap()
            .iter()
            .any(|arg| arg == "--json"));
        assert!(turn["args"]
            .as_array()
            .unwrap()
            .iter()
            .any(|arg| arg == "--skip-git-repo-check"));
        assert_eq!(turn["cwd"].as_str(), dir.path().to_str());
    }
    assert!(turns[0]["prompt"]
        .as_str()
        .unwrap()
        .contains("First question"));
    assert!(turns[1]["prompt"]
        .as_str()
        .unwrap()
        .contains("Second question"));
    assert!(turns[2]["prompt"].as_str().unwrap().contains("follow up"));

    harness.close(&mut app).await?;
    Ok(())
}

/// A reply from a real child process lands on the thread that asked, even when
/// the cursor has moved to another comment by the time it arrives.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_reply_lands_on_its_thread_after_moving_away() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let bin = tempfile::tempdir()?;
    let fake = bin.path().join("claude");
    std::fs::write(
        &fake,
        "#!/bin/sh\n\
         c=$(sed -n 's/^comment: //p' | head -n 1)\n\
         sleep 1\n\
         printf '{\"type\":\"result\",\"is_error\":false,\"result\":\"re: %s\"}\\n' \"$c\"\n",
    )?;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))?;
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", bin.path().display()));

    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "a\nb\nc\nd\ne\n")?;
    repo.commit_all("initial")?;
    let _cwd = CwdGuard::enter(repo.path()).await?;
    let file = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    let mut harness = AppTestHarness::new();
    app.editor.diff.agent = Some(Box::new(helix_term::review_agent::ClaudeChildAgent::new(
        repo.path().to_path_buf(),
    )));

    // Ask on line 0, then go and write another comment on line 3 and send it
    // while the first is still running, and stop on its box.
    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "first<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    assert!(harness.send_keys(&mut app, "3gg<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "second<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    assert!(harness.send_keys(&mut app, "j").await?);

    for _ in 0..40 {
        harness
            .pump(&mut app, std::time::Duration::from_millis(100))
            .await;
        if !app.editor.diff.reviews.any_awaiting() {
            break;
        }
    }

    let texts = |line: u32| -> Vec<String> {
        let thread = app
            .editor
            .diff
            .reviews
            .for_file(&file)
            .find(|thread| thread.line == line)
            .expect("thread");
        thread.messages.iter().map(|m| m.text.clone()).collect()
    };
    assert_eq!(texts(0), vec!["first", "re: first"]);
    assert_eq!(texts(2), vec!["second", "re: second"]);

    std::env::set_var("PATH", path);
    harness.close(&mut app).await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn quitting_asks_while_a_reply_runs_and_q_bang_stops_it() -> anyhow::Result<()> {
    // Regression: `:q` while the agent worked restored the screen and then
    // left Helix running until the turn ended, which could take minutes.
    use std::os::unix::fs::PermissionsExt;

    let bin = tempfile::tempdir()?;
    let pid_file = bin.path().join("pid");
    let fake = bin.path().join("claude");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
            pid_file.display()
        ),
    )?;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))?;
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", bin.path().display()));

    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "a\nb\n")?;
    repo.commit_all("initial")?;
    let _cwd = CwdGuard::enter(repo.path()).await?;
    let file = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&file, None).build()?;
    let mut harness = AppTestHarness::new();
    app.editor.diff.agent = Some(Box::new(helix_term::review_agent::ClaudeChildAgent::new(
        repo.path().to_path_buf(),
    )));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "why?<C-s>").await?);
    // The spinner keeps redrawing while the reply runs, so the editor is
    // never idle and `send_keys` would wait forever.
    let pump = std::time::Duration::from_millis(300);
    harness
        .send_keys_pumping(&mut app, "<space>mRS", pump)
        .await?;
    let mut pid = None;
    for _ in 0..40 {
        harness
            .pump(&mut app, std::time::Duration::from_millis(50))
            .await;
        pid = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if pid.is_some() {
            break;
        }
    }
    let pid = pid.expect("the agent started");

    harness.send_keys_pumping(&mut app, ":q<ret>", pump).await?;
    assert_eq!(app.editor.tree.views().count(), 1, ":q must not quit");
    let status = app
        .editor
        .get_status()
        .map(|(text, _)| text.to_string())
        .unwrap_or_default();
    assert!(status.contains("still being written"), "{status}");

    let started = std::time::Instant::now();
    harness.close(&mut app).await?;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        ":q! waited {:?} for the agent",
        started.elapsed()
    );
    std::env::set_var("PATH", path);

    let alive = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|out| {
            let stat = String::from_utf8_lossy(&out.stdout);
            !stat.trim().is_empty() && !stat.trim().starts_with('Z')
        });
    assert!(!alive, "the agent must not outlive Helix");

    let thread = app.editor.diff.reviews.iter().next().expect("thread");
    assert!(!thread.awaiting);
    let last = thread.messages.last().expect("messages");
    assert!(
        last.text.contains("stopped: Helix quit"),
        "the cut-short reply says so: {:?}",
        last.text
    );
    Ok(())
}

/// Opening the reply box on an older entry and cancelling it must not throw
/// away the entries after it: nothing has been written to replace them.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_reply_from_an_older_entry_keeps_the_thread() -> anyhow::Result<()> {
    use helix_view::review::agent::AgentEvent;

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;
    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();
    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "first<C-s>").await?);
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    let id = sent.lock().unwrap()[0].0;
    app.editor
        .diff
        .reviews
        .apply_agent_event(AgentEvent::Completed(id, "answer".into()));

    // Stop on the box, walk back to the question, open a reply and cancel it.
    assert!(harness.send_keys(&mut app, "j<C-left>").await?);
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().view_index(), 0);
    assert!(harness.send_keys(&mut app, "c").await?);
    assert!(harness.send_keys(&mut app, "<esc>").await?);

    let thread = app.editor.diff.reviews.get(id).unwrap();
    assert_eq!(thread.entry_count(), 2, "the answer must survive an Esc");
    assert_eq!(thread.entry(1).unwrap().text, "answer");
    assert!(!thread.rewound);

    harness.close(&mut app).await?;
    Ok(())
}

/// Two threads can end up on one line, for instance when one is orphaned onto
/// it. `j` stops on each box in turn, and a reply goes to the box it was typed
/// under rather than to the first thread on the line.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_goes_to_the_focused_box_when_two_share_a_line() -> anyhow::Result<()> {
    use helix_view::review::agent::AgentEvent;

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;
    let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
    let mut harness = AppTestHarness::new();
    let fake = FakeAgent::default();
    let sent = fake.sent.clone();
    app.editor.diff.agent = Some(Box::new(fake));

    assert!(harness.send_keys(&mut app, "<space>mRc").await?);
    assert!(harness.send_keys(&mut app, "top<C-s>").await?);
    let top = app.editor.diff.reviews.pending().next().unwrap().id;
    let (path, rev) = {
        let thread = app.editor.diff.reviews.get(top).unwrap();
        (thread.file.clone(), thread.rev.clone())
    };
    let bottom = app.editor.diff.reviews.draft(path, rev, 1, "bottom".into());
    // `draft` reuses a thread already on the line, so put it there the way an
    // orphaned thread arrives: by its line moving.
    app.editor.diff.reviews.get_mut(bottom).unwrap().line = 0;
    assert!(harness.send_keys(&mut app, "<space>mRS").await?);
    assert_eq!(sent.lock().unwrap().len(), 2);
    for id in [top, bottom] {
        app.editor
            .diff
            .reviews
            .apply_agent_event(AgentEvent::Completed(id, "answer".into()));
    }

    assert!(harness.send_keys(&mut app, "j").await?);
    assert_eq!(app.editor.diff.reviews.focused, Some(top));
    assert!(harness.send_keys(&mut app, "j").await?);
    assert_eq!(app.editor.diff.reviews.focused, Some(bottom));

    assert!(harness.send_keys(&mut app, "c").await?);
    assert!(harness.send_keys(&mut app, "for the bottom<C-s>").await?);
    assert_eq!(
        app.editor
            .diff
            .reviews
            .get(bottom)
            .unwrap()
            .draft
            .as_deref(),
        Some("for the bottom")
    );
    assert_eq!(app.editor.diff.reviews.get(top).unwrap().draft, None);

    harness.close(&mut app).await?;
    Ok(())
}

/// Every body row the renderer recorded for `view` shows that body line, on
/// the terminal row the mouse reports for it. Returns how many rows it checked.
#[cfg(not(windows))]
fn assert_hits_on_their_rows(app: &Application, view: helix_view::ViewId, id: ThreadId) -> usize {
    let screen = app.screen_rows();
    // Inside the view's own pane: two panes on one document show the same box
    // on the same rows of each, so the text alone could match the wrong pane.
    let pane = {
        let view = app.editor.tree.get(view);
        view.inner_area(app.editor.document(view.doc).unwrap())
    };
    let hits: Vec<_> = app
        .editor
        .diff
        .reviews
        .hits
        .borrow()
        .iter()
        .filter(|hit| hit.view == view && hit.thread == id)
        .copied()
        .collect();
    let mut checked = 0;
    for hit in hits {
        assert!(
            (pane.top()..pane.bottom()).contains(&hit.row),
            "row {} is outside the pane, rows {}..{}",
            hit.row,
            pane.top(),
            pane.bottom()
        );
        let Some(body) = hit.body else {
            continue;
        };
        let shown: String = screen[hit.row as usize]
            .chars()
            .skip(hit.x as usize)
            .take(hit.width as usize)
            .collect();
        assert!(
            shown.contains(&format!("reply row {body}")),
            "body line {body} is recorded on row {} but that row shows {:?}",
            hit.row,
            shown.trim_end()
        );
        checked += 1;
    }
    checked
}

/// A reply of `rows` list items, `reply row 0` onwards, one body line each.
#[cfg(not(windows))]
fn numbered_reply(rows: usize) -> String {
    (0..rows).map(|n| format!("- reply row {n}\n")).collect()
}

/// The wheel moves complete replies through the same viewport as the code.
#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn the_wheel_over_a_tall_reply_scrolls_its_virtual_rows() -> anyhow::Result<()> {
    use termina::event::MouseEventKind;
    let text: String = (0..400).map(|n| format!("code {n}\n")).collect();
    let file = temp_file_with_contents(text)?;
    let (mut app, mut harness, id) = app_with_reply(file.path(), &numbered_reply(200)).await?;
    let before = app.screen_rows();
    let (row, x) = painted(&app, id, Some(0));
    harness
        .mouse(&mut app, MouseEventKind::ScrollDown, row, x + 3)
        .await?;
    let view = app.editor.tree.get(app.editor.tree.focus);
    assert_eq!(
        app.editor
            .document(view.doc)
            .unwrap()
            .view_offset(view.id)
            .vertical_offset,
        3
    );
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().scroll.get(), 0);
    let after = app.screen_rows();
    for row in 0..view.inner_height() - 3 {
        assert_eq!(
            after[row].trim_end().replace('▌', "▏"),
            before[row + 3].trim_end()
        );
    }
    harness
        .mouse(&mut app, MouseEventKind::ScrollUp, row, x + 3)
        .await?;
    let view = app.editor.tree.get(app.editor.tree.focus);
    assert_eq!(
        app.editor
            .document(view.doc)
            .unwrap()
            .view_offset(view.id)
            .vertical_offset,
        0
    );
    harness.close(&mut app).await?;
    Ok(())
}

/// `]C` lands on the box itself, so the keys that act on a box -- here
/// `Space-y` -- work without stopping on it with `j` first.
#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn bracket_c_focuses_the_box_it_lands_on() -> anyhow::Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;
    let (mut app, mut harness, id) = app_with_reply(file.path(), "alpha\nbeta").await?;

    assert!(harness.send_keys(&mut app, "ge").await?);
    assert_eq!(app.editor.diff.reviews.focused, None);
    assert!(harness.send_keys(&mut app, "]C").await?);
    assert_eq!(focused_cursor_line(&app), 0);
    assert_eq!(app.editor.diff.reviews.focused, Some(id));

    assert!(harness.send_keys(&mut app, "<space>y").await?);
    let clipboard: Vec<String> = app
        .editor
        .registers
        .read('+', &app.editor)
        .map(|values| values.map(|value| value.to_string()).collect())
        .unwrap_or_default();
    assert_eq!(clipboard, vec!["alpha\nbeta".to_string()]);

    // Walk the second reply row before carrying on into code.
    assert!(harness.send_keys(&mut app, "j").await?);
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 1);
    assert_eq!(app.editor.diff.reviews.focused, Some(id));
    assert!(harness.send_keys(&mut app, "j").await?);
    assert_eq!(focused_cursor_line(&app), 1);
    assert_eq!(app.editor.diff.reviews.focused, None);

    harness.close(&mut app).await?;
    Ok(())
}

/// Scrolled until the view starts partway into a box, the box moves up with
/// the code. It used to stay where it was, with the code drawn over its bottom
/// rows, blank rows above it and the line numbers out by the scroll.
#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn scrolling_into_a_box_moves_it_with_the_code() -> anyhow::Result<()> {
    use termina::event::{MouseButton, MouseEventKind};

    let file = tempfile::NamedTempFile::new()?;
    let text: String = (0..400).map(|n| format!("code {n}\n")).collect();
    std::fs::write(file.path(), &text)?;
    let (mut app, mut harness, id) = app_with_reply(file.path(), &numbered_reply(10)).await?;
    harness
        .pump(&mut app, std::time::Duration::from_millis(200))
        .await;
    let before = app.screen_rows();

    // One wheel step is three rows. The box under line 0 is taller than that,
    // so the view now starts inside it.
    harness
        .mouse(&mut app, MouseEventKind::ScrollDown, 10, 20)
        .await?;
    let (vertical_offset, view_height) = {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        (
            doc.view_offset(view.id).vertical_offset,
            view.inner_height(),
        )
    };
    assert_eq!(vertical_offset, 3, "the view should start inside the box");

    let after = app.screen_rows();
    for row in 0..view_height - 3 {
        assert_eq!(
            after[row].trim_end().replace('▌', "▏"),
            before[row + 3].trim_end(),
            "row {row} should show what row {} showed before the scroll",
            row + 3
        );
    }

    // The box rows the mouse can find are the ones on screen, where they are.
    let view = app.editor.tree.focus;
    assert_eq!(
        assert_hits_on_their_rows(&app, view, id),
        9,
        "the header and first body row are scrolled off; body rows 1 through 9 remain"
    );
    let row = after
        .iter()
        .position(|row| row.contains("reply row 4"))
        .expect("body line 4 should be on screen") as u16;
    harness
        .mouse(&mut app, MouseEventKind::Down(MouseButton::Left), row, 10)
        .await?;
    assert_eq!(app.editor.diff.reviews.focused, Some(id));
    assert_eq!(
        app.editor.diff.reviews.get(id).unwrap().cursor,
        4,
        "the press should land on the row it was over"
    );

    harness.close(&mut app).await?;
    Ok(())
}

/// A box in a pane that does not start at the top of the terminal records its
/// rows in terminal coordinates, so a click in the lower of two panes lands on
/// the row it was over.
#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn a_click_on_a_box_in_a_lower_split_lands_on_its_row() -> anyhow::Result<()> {
    use termina::event::{MouseButton, MouseEventKind};

    let file = tempfile::NamedTempFile::new()?;
    std::fs::write(file.path(), "one\ntwo\nthree\n")?;
    let (mut app, mut harness, id) = app_with_reply(file.path(), &numbered_reply(5)).await?;

    assert!(harness.send_keys(&mut app, ":hsplit<ret>").await?);
    let lower = app.editor.tree.focus;
    let top = {
        let view = app.editor.tree.get(lower);
        view.inner_area(app.editor.document(view.doc).unwrap()).y
    };
    assert!(top > 0, "the focused pane should be the lower one");

    assert_eq!(assert_hits_on_their_rows(&app, lower, id), 5);
    let row = app
        .editor
        .diff
        .reviews
        .hits
        .borrow()
        .iter()
        .find(|hit| hit.view == lower && hit.body == Some(3))
        .expect("body line 3 should be painted in the lower pane")
        .row;
    assert!(row > top, "the lower pane's box is below its top edge");
    harness
        .mouse(&mut app, MouseEventKind::Down(MouseButton::Left), row, 10)
        .await?;
    assert_eq!(app.editor.tree.focus, lower);
    assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 3);

    // `close` quits one view, so leave only one.
    assert!(harness.send_keys(&mut app, "<esc><C-w>o").await?);
    harness.close(&mut app).await?;
    Ok(())
}

/// A view that starts inside a box stays there when a split narrows it and
/// when closing the split widens it again. The rows drawn at the old width
/// used to be dropped as soon as the width changed, so the cursor check the
/// split runs laid the view out as if the box were not there, and scrolled it
/// up out of the box.
#[tokio::test(flavor = "multi_thread")]
#[cfg(not(windows))]
async fn a_view_inside_a_box_stays_there_through_a_split() -> anyhow::Result<()> {
    use termina::event::MouseEventKind;

    let file = tempfile::NamedTempFile::new()?;
    let text: String = (0..400).map(|n| format!("code {n}\n")).collect();
    std::fs::write(file.path(), &text)?;
    let (mut app, mut harness, _) = app_with_reply(file.path(), &numbered_reply(10)).await?;
    harness
        .mouse(&mut app, MouseEventKind::ScrollDown, 10, 20)
        .await?;

    let offset = |app: &Application, view: helix_view::ViewId| {
        let doc = app.editor.document(app.editor.tree.get(view).doc).unwrap();
        let offset = doc.view_offset(view);
        (offset.anchor, offset.vertical_offset)
    };
    let first = app.editor.tree.focus;
    let inside = offset(&app, first);
    assert_eq!(inside.1, 3, "the view should start inside the box");

    assert!(harness.send_keys(&mut app, ":vsplit<ret>").await?);
    assert_eq!(offset(&app, first), inside, "narrowing the view moved it");
    assert_eq!(offset(&app, app.editor.tree.focus), inside);

    assert!(harness.send_keys(&mut app, "<C-w>o").await?);
    assert_eq!(
        offset(&app, app.editor.tree.focus),
        inside,
        "widening the view moved it"
    );

    harness.close(&mut app).await?;
    Ok(())
}

/// Spacers line a split's panes up with each other. A single-pane diff has
/// nothing to line up with, and used to show a blank row for every deleted
/// line anyway.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_split_diff_holds_spacer_rows() -> anyhow::Result<()> {
    let repo = GitRepoFixture::new()?;
    repo.write_file("tracked.rs", "one\ntwo\nthree\nfour\n")?;
    repo.commit_all("initial")?;
    repo.write_file("tracked.rs", "one\nfour\n")?;

    let _cwd = CwdGuard::enter(repo.path()).await?;
    let path = repo.file("tracked.rs");
    let mut app = AppBuilder::new().with_file(&path, None).build()?;
    let mut harness = AppTestHarness::new();

    assert!(harness.send_keys(&mut app, "<space>g").await?);
    assert!(harness.wait_for_idle(&mut app).await?);
    assert!(harness.send_keys(&mut app, "<ret>").await?);
    assert_eq!(
        app.editor.diff.views.len(),
        1,
        "default diff is single-pane"
    );
    assert_eq!(focused_plan_row_count(&app), 0);

    assert!(harness.send_keys(&mut app, "<space>mv").await?);
    let diff_state = app.editor.diff.views[&app.editor.tree.focus].clone();
    assert!(diff_state.is_working_view(app.editor.tree.focus));
    assert_eq!(
        focused_plan_row_count(&app),
        2,
        "the working pane should hold a row for each of the two deleted lines"
    );

    assert!(harness.send_keys(&mut app, "<space>mv").await?);
    assert_eq!(focused_plan_row_count(&app), 0);

    harness.close(&mut app).await?;
    Ok(())
}

#[cfg(not(windows))]
mod navigation {
    use super::*;
    use helix_view::review::agent::AgentEvent;
    use termina::event::{MouseButton, MouseEventKind};

    async fn small_reply(
        line: usize,
        rows: usize,
    ) -> anyhow::Result<(
        tempfile::NamedTempFile,
        Application,
        AppTestHarness,
        ThreadId,
    )> {
        let text: String = (0..400).map(|n| format!("code {n}\n")).collect();
        small_reply_in(text, line, rows, false).await
    }

    async fn small_reply_in(
        text: String,
        line: usize,
        rows: usize,
        wrap: bool,
    ) -> anyhow::Result<(
        tempfile::NamedTempFile,
        Application,
        AppTestHarness,
        ThreadId,
    )> {
        let file = temp_file_with_contents(text)?;
        let mut config = test_config();
        config.editor.soft_wrap.enable = Some(wrap);
        let mut app = AppBuilder::new()
            .with_file(file.path(), None)
            .with_config(config)
            .build()?;
        app.resize_test_terminal(80, 24);
        let mut harness = AppTestHarness::new();
        let fake = FakeAgent::default();
        let sent = fake.sent.clone();
        app.editor.diff.agent = Some(Box::new(fake));
        harness
            .send_keys(&mut app, &format!("{}G<space>mRcwhy?<C-S-s>", line + 1))
            .await?;
        let id = sent.lock().unwrap()[0].0;
        app.editor
            .diff
            .reviews
            .apply_agent_event(AgentEvent::Completed(id, numbered_reply(rows)));
        harness.send_keys(&mut app, "<esc>").await?;
        assert_eq!(app.screen().area.height, 24);
        Ok((file, app, harness, id))
    }

    fn offset(app: &Application) -> helix_view::view::ViewPosition {
        let view = app.editor.tree.get(app.editor.tree.focus);
        app.editor.document(view.doc).unwrap().view_offset(view.id)
    }

    fn visual_top(app: &Application) -> usize {
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        let offset = doc.view_offset(view.id);
        let fmt = doc.text_format(view.inner_width(doc), None);
        let annotations = view.text_annotations(doc, None);
        helix_core::visual_offset_from_block(
            doc.text().slice(..),
            0,
            offset.anchor,
            &fmt,
            &annotations,
        )
        .0
        .row + offset.vertical_offset
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_at_eof_can_be_scrolled_to_its_last_row() -> anyhow::Result<()> {
        let (_file, mut app, mut harness, id) =
            small_reply_in("last line".into(), 0, 80, false).await?;
        let before = visual_top(&app);
        for step in 1..=20 {
            harness
                .mouse(&mut app, MouseEventKind::ScrollDown, 10, 0)
                .await?;
            assert_eq!(visual_top(&app), before + step * 3);
        }
        harness.send_keys(&mut app, "j30j").await?;
        let cursor = app.editor.diff.reviews.get(id).unwrap().cursor;
        assert_eq!(cursor, 79);
        assert!(app
            .editor
            .diff
            .reviews
            .hits
            .borrow()
            .iter()
            .any(|hit| { hit.thread == id && hit.body == Some(cursor) }));
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wrapped_code_can_be_walked_after_leaving_a_long_reply() -> anyhow::Result<()> {
        let text = format!("{}\nnext line\n", "wrapped code ".repeat(20));
        let (_file, mut app, mut harness, id) = small_reply_in(text, 0, 40, true).await?;
        harness.send_keys(&mut app, "j30j").await?;
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 30);
        assert!(app
            .editor
            .diff
            .reviews
            .hits
            .borrow()
            .iter()
            .any(|hit| { hit.thread == id && hit.body == Some(30) }));
        harness.send_keys(&mut app, "10j").await?;
        assert!(app.editor.diff.reviews.focused.is_none());
        assert_eq!(focused_cursor_line(&app), 0);
        harness.send_keys(&mut app, "j").await?;
        assert!(app.editor.diff.reviews.focused.is_none());
        harness.send_keys(&mut app, "jjjj").await?;
        assert!(focused_cursor_line(&app) > 0);
        harness.send_keys(&mut app, "kkkkk").await?;
        assert_eq!(app.editor.diff.reviews.focused, Some(id));
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 39);
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reading_a_long_reply_keeps_the_linked_diff_at_its_code_anchor() -> anyhow::Result<()> {
        let repo = GitRepoFixture::new()?;
        let text: String = (0..400).map(|n| format!("code {n}\n")).collect();
        repo.write_file("tracked.txt", &text)?;
        repo.commit_all("initial")?;
        repo.write_file("tracked.txt", &text.replacen("code 0", "changed 0", 1))?;
        let _cwd = CwdGuard::enter(repo.path()).await?;
        let path = repo.file("tracked.txt");
        let mut app = AppBuilder::new().with_file(&path, None).build()?;
        app.resize_test_terminal(100, 24);
        app.editor.open_diff_view(&path, "HEAD", Some(true))?;
        let state = app.editor.diff.views[&app.editor.tree.focus].clone();
        app.editor.focus(state.working_view_id);
        let mut harness = AppTestHarness::new();
        let fake = FakeAgent::default();
        let sent = fake.sent.clone();
        app.editor.diff.agent = Some(Box::new(fake));
        harness
            .send_keys(&mut app, "gg<space>mRcwhy?<C-S-s>")
            .await?;
        let id = sent.lock().unwrap()[0].0;
        app.editor
            .diff
            .reviews
            .apply_agent_event(AgentEvent::Completed(id, numbered_reply(80)));
        harness.send_keys(&mut app, "<esc>j30j").await?;
        assert_eq!(app.editor.diff.reviews.focused, Some(id));
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 30);
        assert!(
            offset(&app).vertical_offset > 0,
            "source offset {:?}, screen:\n{}",
            offset(&app),
            app.screen_rows().join("\n")
        );
        let base = app.editor.document(state.base_doc_id).unwrap();
        let partner = base.view_offset(state.base_view_id);
        assert_eq!(base.text().char_to_line(partner.anchor), 0);
        assert_eq!(partner.vertical_offset, 0);
        let _ = app.close().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn j_k_cross_a_long_reply_without_pulling_back_to_the_code_anchor() -> anyhow::Result<()>
    {
        let (_file, mut app, mut harness, _id) = small_reply(0, 80).await?;
        harness.send_keys(&mut app, "j").await?;
        for _ in 0..12 {
            let before = visual_top(&app);
            harness.send_keys(&mut app, "jjjjjjj").await?;
            let after = visual_top(&app);
            assert!(
                after >= before && after - before <= 7,
                "down moved from {before} to {after}"
            );
        }
        assert!(focused_cursor_line(&app) > 0);
        for _ in 0..12 {
            let before = visual_top(&app);
            harness.send_keys(&mut app, "kkkkkkk").await?;
            let after = visual_top(&app);
            assert!(
                after <= before && before - after <= 7,
                "up moved from {before} to {after}"
            );
        }
        assert_eq!(visual_top(&app), 0);
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn keyboard_continues_at_the_position_reached_with_the_mouse() -> anyhow::Result<()> {
        let (_file, mut app, mut harness, id) = small_reply(0, 200).await?;
        let (row, x) = painted(&app, id, Some(0));
        harness
            .mouse(&mut app, MouseEventKind::ScrollDown, row, x + 3)
            .await?;
        assert_eq!(app.editor.diff.reviews.focused, Some(id));
        let before = offset(&app);
        let cursor = app.editor.diff.reviews.get(id).unwrap().cursor;
        harness.send_keys(&mut app, "j").await?;
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, cursor + 1);
        assert_eq!(offset(&app), before);
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wheel_on_a_header_with_no_visible_body_scrolls_code() -> anyhow::Result<()> {
        let (_file, mut app, mut harness, id) = small_reply(20, 40).await?;
        {
            let view_id = app.editor.tree.focus;
            let doc_id = app.editor.tree.get(view_id).doc;
            app.editor
                .document_mut(doc_id)
                .unwrap()
                .set_view_offset(view_id, Default::default());
        }
        helix_event::request_redraw();
        harness
            .pump(&mut app, std::time::Duration::from_millis(200))
            .await;
        assert!(!app
            .editor
            .diff
            .reviews
            .hits
            .borrow()
            .iter()
            .any(|hit| hit.thread == id && hit.body.is_some()));
        let (row, x) = painted(&app, id, None);
        let before = offset(&app);
        harness
            .mouse(&mut app, MouseEventKind::ScrollDown, row, x + 3)
            .await?;
        assert_ne!(offset(&app), before);
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().scroll.get(), 0);
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wheel_crosses_a_screen_filling_reply_without_jumping_in_either_direction(
    ) -> anyhow::Result<()> {
        let (_file, mut app, mut harness, _id) = small_reply(17, 40).await?;
        let mut top = visual_top(&app);
        for _ in 0..24 {
            harness
                .mouse(&mut app, MouseEventKind::ScrollDown, 10, 0)
                .await?;
            assert_eq!(
                visual_top(&app),
                top + 3,
                "one wheel step must move only three visible rows"
            );
            top += 3;
        }
        assert!(
            focused_cursor_line(&app) > 17,
            "the wheel must reach regular code below the reply"
        );
        for _ in 0..24 {
            harness
                .mouse(&mut app, MouseEventKind::ScrollUp, 10, 0)
                .await?;
            assert_eq!(visual_top(&app), top - 3);
            top -= 3;
        }
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn j_k_walk_reply_rows_and_cross_back_into_code() -> anyhow::Result<()> {
        let (_file, mut app, mut harness, id) = small_reply(0, 3).await?;
        harness.send_keys(&mut app, "j").await?;
        assert_eq!(app.editor.diff.reviews.focused, Some(id));
        assert!(app.screen_rows().join("\n").contains("REVIEW"));
        assert!(app.screen_rows().join("\n").contains("▶ agent"));
        harness.send_keys(&mut app, "j").await?;
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 1);
        assert_eq!(focused_cursor_line(&app), 0);
        harness.send_keys(&mut app, "jj").await?;
        assert!(app.editor.diff.reviews.focused.is_none());
        assert_eq!(focused_cursor_line(&app), 1);
        harness.send_keys(&mut app, "k").await?;
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 2);
        harness.send_keys(&mut app, "kkk").await?;
        assert!(app.editor.diff.reviews.focused.is_none());
        assert_eq!(focused_cursor_line(&app), 0);
        harness.send_keys(&mut app, "j2j").await?;
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 2);
        assert_eq!(app.editor.diff.reviews.focused, Some(id));
        harness.send_keys(&mut app, "<esc>").await?;
        assert!(app.editor.diff.reviews.focused.is_none());
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn keyboard_reading_keeps_the_reply_visible_near_the_bottom() -> anyhow::Result<()> {
        let (_file, mut app, mut harness, id) = small_reply(17, 200).await?;
        harness.send_keys(&mut app, "j8j").await?;
        let cursor = app.editor.diff.reviews.get(id).unwrap().cursor;
        assert_eq!(cursor, 8);
        assert!(
            app.editor
                .diff
                .reviews
                .hits
                .borrow()
                .iter()
                .any(|hit| { hit.thread == id && hit.body == Some(cursor) }),
            "the reply cursor must remain visible in a 24-row terminal"
        );
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replying_after_reading_a_tall_message_keeps_the_input_visible() -> anyhow::Result<()> {
        let (_file, mut app, mut harness, _id) = small_reply(0, 80).await?;
        harness.send_keys(&mut app, "j40j").await?;
        assert!(offset(&app).vertical_offset > 0);
        harness.send_keys(&mut app, "cnew reply").await?;
        assert!(app.editor.diff.reviews.composing.is_some());
        assert_eq!(visual_top(&app), 0);
        assert!(app.screen_rows()[0].contains("code 0"));
        assert!(app.screen_rows()[2].contains("new reply"));
        harness.send_keys(&mut app, "<esc>").await?;
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_long_history_entry_can_be_read_while_composing_a_reply() -> anyhow::Result<()> {
        let (_file, mut app, mut harness, id) = small_reply(0, 80).await?;
        harness.send_keys(&mut app, "jc<C-left><C-right>").await?;
        harness.send_keys(&mut app, &"<C-down>".repeat(40)).await?;
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().cursor, 40);
        assert!(app
            .editor
            .diff
            .reviews
            .hits
            .borrow()
            .iter()
            .any(|hit| { hit.thread == id && hit.body == Some(40) }));
        assert!(app.editor.diff.reviews.composing.is_some());
        harness.send_keys(&mut app, "<esc>").await?;
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn page_keys_traverse_reply_rows_and_continue_into_code() -> anyhow::Result<()> {
        let (_file, mut app, mut harness, id) = small_reply(0, 200).await?;
        harness.send_keys(&mut app, "j").await?;
        let height = app.editor.tree.get(app.editor.tree.focus).inner_height();
        let before = visual_top(&app);
        harness.send_keys(&mut app, "<pagedown>").await?;
        assert_eq!(visual_top(&app), before + height);
        assert!(app.editor.diff.reviews.get(id).unwrap().cursor >= height);
        harness.send_keys(&mut app, "<pageup><C-d><C-u>").await?;
        assert_eq!(visual_top(&app), before);
        harness.send_keys(&mut app, "190j").await?;
        let before = visual_top(&app);
        harness.send_keys(&mut app, "<pagedown>").await?;
        assert_eq!(visual_top(&app), before + height);
        assert!(app.editor.diff.reviews.focused.is_none());
        assert!(focused_cursor_line(&app) > 0);
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clicking_code_and_code_commands_release_comment_focus() -> anyhow::Result<()> {
        let (_file, mut app, mut harness, id) = small_reply(0, 3).await?;
        harness.send_keys(&mut app, "j").await?;
        let pos = app.editor.cursor().0.unwrap();
        harness
            .mouse(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                pos.row as u16,
                pos.col as u16 + 1,
            )
            .await?;
        harness
            .mouse(
                &mut app,
                MouseEventKind::Up(MouseButton::Left),
                pos.row as u16,
                pos.col as u16 + 1,
            )
            .await?;
        assert!(app.editor.diff.reviews.focused.is_none());
        let count = app.editor.diff.reviews.get(id).unwrap().entry_count();
        harness.send_keys(&mut app, "d").await?;
        assert_eq!(
            app.editor.diff.reviews.get(id).unwrap().entry_count(),
            count
        );
        harness.send_keys(&mut app, "jl").await?;
        assert!(
            app.editor.diff.reviews.focused.is_none(),
            "moving in code must leave review focus"
        );
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn full_messages_can_fill_small_panes_and_collapsed_comments_still_scroll(
    ) -> anyhow::Result<()> {
        let (_file, mut app, mut harness, id) = small_reply(0, 200).await?;
        for height in [8, 24, 60] {
            app.resize_test_terminal(80, height);
            harness.send_keys(&mut app, "<esc>").await?;
            let body_rows = app
                .editor
                .diff
                .reviews
                .hits
                .borrow()
                .iter()
                .filter(|hit| hit.thread == id && hit.body.is_some())
                .count();
            assert!(body_rows >= height as usize / 2);
            assert_eq!(
                focused_plan_row_count(&app),
                201,
                "the full reply remains in the visual layout"
            );
        }
        harness.send_keys(&mut app, "<space>mRt").await?;
        let (row, x) = painted(&app, id, None);
        let before = visual_top(&app);
        harness
            .mouse(&mut app, MouseEventKind::ScrollDown, row, x + 3)
            .await?;
        assert_eq!(visual_top(&app), before + 3);
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unhandled_composer_shortcuts_do_not_edit_code() -> anyhow::Result<()> {
        let file = temp_file_with_contents("123\nsecond\n")?;
        let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
        let mut harness = AppTestHarness::new();
        harness.send_keys(&mut app, "<space>mRcHello<C-a>").await?;
        let view = app.editor.tree.get(app.editor.tree.focus);
        assert_eq!(
            app.editor.document(view.doc).unwrap().text().to_string(),
            "123\nsecond\n"
        );
        harness.send_keys(&mut app, "<esc>").await?;
        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn split_diff_panes_stay_aligned_with_review_draft_and_composer() -> anyhow::Result<()> {
        let repo = GitRepoFixture::new()?;
        repo.write_file("aligned.txt", "first_old\nsecond_line\nthird_line\n")?;
        repo.commit_all("base")?;
        repo.write_file("aligned.txt", "first_new\nsecond_line\nthird_line\n")?;

        let _cwd = CwdGuard::enter(repo.path()).await?;
        let file = repo.file("aligned.txt");

        let mut app = AppBuilder::new().with_file(&file, None).build()?;
        app.resize_test_terminal(100, 20);
        let mut harness = AppTestHarness::new();

        app.editor
            .open_diff_view(&file, "HEAD", Some(true))
            .expect("split diff should open");
        harness
            .pump(&mut app, std::time::Duration::from_millis(400))
            .await;
        assert_eq!(
            app.editor.tree.views().count(),
            2,
            "expected side-by-side split diff"
        );

        let assert_second_line_aligned = |app: &Application, stage: &str| {
            let rows = app.rendered_text();
            let matching_rows: Vec<(usize, &String)> = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.contains("second_line"))
                .collect();
            assert_eq!(
                matching_rows.len(),
                1,
                "{stage}: `second_line` should appear on the exact same screen row in both panes, got: {matching_rows:#?}\nfull:\n{}",
                rows.join("\n")
            );
            assert_eq!(
                matching_rows[0].1.matches("second_line").count(),
                2,
                "{stage}: both panes should render `second_line` on row {}: {:?}",
                matching_rows[0].0,
                matching_rows[0].1
            );
        };

        assert_second_line_aligned(&app, "initial split diff");

        // Open composer on line 1 in working pane.
        harness
            .send_keys_pumping(
                &mut app,
                "<space>mRcDraft note",
                std::time::Duration::from_millis(200),
            )
            .await?;
        assert_second_line_aligned(&app, "while composer is open");

        // Save draft box.
        harness
            .send_keys_pumping(&mut app, "<C-s>", std::time::Duration::from_millis(200))
            .await?;
        assert_second_line_aligned(&app, "with saved draft box");

        // Hide review boxes and verify alignment holds.
        harness
            .send_keys_pumping(&mut app, "<space>mRh", std::time::Duration::from_millis(200))
            .await?;
        assert_second_line_aligned(&app, "after hiding review boxes");

        let _ = app.close().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_as_detaches_review_anchors_from_original_file() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let orig = dir.path().join("orig.txt");
        let copy = dir.path().join("copy.txt");
        std::fs::write(&orig, "line1\nline2\nline3\n")?;

        let mut app = AppBuilder::new().with_file(&orig, None).build()?;
        let mut harness = AppTestHarness::new();

        // Create a draft comment on line 2 of orig.txt (0-based line 1).
        assert!(harness.send_keys(&mut app, "j<space>mRcNote on line 2<C-s>").await?);
        let id = app.editor.diff.reviews.iter().next().unwrap().id;
        assert_eq!(app.editor.diff.reviews.get(id).unwrap().line, 1);

        // Save As to copy.txt; anchors tied to orig.txt must be detached.
        assert!(
            harness
                .send_keys(&mut app, &format!(":w {}<ret>", copy.display()))
                .await?
        );
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        assert!(
            doc.review_anchors.is_empty(),
            "Save As should detach review anchors belonging to the previous path"
        );

        // Insert lines at the top of copy.txt and save; orig.txt's thread line must stay 1.
        assert!(harness.send_keys(&mut app, "ggOnew1<ret>new2<esc>:w<ret>").await?);
        app.editor.save_reviews();
        assert_eq!(
            app.editor.diff.reviews.get(id).unwrap().line,
            1,
            "edits after Save As must not shift the original file's review thread"
        );

        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn za_folds_and_unfolds_focused_review_thread_only() -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), "alpha\nbeta\ngamma\n")?;
        let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
        let mut harness = AppTestHarness::new();

        assert!(harness.send_keys(&mut app, "<space>mRcinitial note<C-s>").await?);
        let id = app.editor.diff.reviews.iter().next().unwrap().id;
        assert!(app.editor.diff.reviews.focused.is_none());
        assert!(!app.editor.diff.reviews.get(id).unwrap().collapsed);

        // On the code line (not focused on the reply box), `za` leaves the thread open.
        assert!(harness.send_keys(&mut app, "za").await?);
        assert!(
            !app.editor.diff.reviews.get(id).unwrap().collapsed,
            "`za` on a code line must not fold the review thread"
        );

        // Focus the reply box: `za` folds it while keeping focus, and `za` again unfolds it.
        assert!(harness.send_keys(&mut app, "j").await?);
        assert_eq!(app.editor.diff.reviews.focused, Some(id));
        assert!(harness.send_keys(&mut app, "za").await?);
        assert!(
            app.editor.diff.reviews.get(id).unwrap().collapsed,
            "`za` on a focused reply should fold the thread"
        );
        assert_eq!(
            app.editor.diff.reviews.focused,
            Some(id),
            "folding via `za` should keep the thread focused"
        );
        assert!(harness.send_keys(&mut app, "za").await?);
        assert!(
            !app.editor.diff.reviews.get(id).unwrap().collapsed,
            "`za` on a focused folded thread should unfold it"
        );

        // While editing in the comment composer, typing `za` writes text rather than folding.
        assert!(harness.send_keys(&mut app, "c za<C-s>").await?);
        assert!(!app.editor.diff.reviews.get(id).unwrap().collapsed);
        assert_eq!(
            app.editor.diff.reviews.get(id).unwrap().draft.as_deref(),
            Some("initial note za")
        );

        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn comment_picker_marks_folded_threads_with_plus() -> anyhow::Result<()> {
        let repo = GitRepoFixture::new()?;
        repo.write_file("note.rs", "one\ntwo\nthree\n")?;
        repo.commit_all("initial")?;
        let _cwd = CwdGuard::enter(repo.path()).await?;

        let mut app = AppBuilder::new().with_file(repo.file("note.rs"), None).build()?;
        let mut harness = AppTestHarness::new();

        assert!(harness.send_keys(&mut app, "<space>mRcfolded thread<C-s>").await?);
        // Focus the first thread and fold it with `za`.
        assert!(harness.send_keys(&mut app, "jza").await?);

        place_cursor(&mut app, 2);
        assert!(harness.send_keys(&mut app, "<space>mRcopen thread<C-s>").await?);

        assert!(harness.send_keys(&mut app, "<space>mRJ").await?);
        let rows = app.screen_rows();
        let header_idx = rows
            .iter()
            .position(|row| row.contains("flags") && row.contains("location"))
            .unwrap_or_else(|| panic!("picker header missing:\n{}", rows.join("\n")));
        let picker_rows = &rows[header_idx + 1..];
        let folded_row = picker_rows
            .iter()
            .find(|row| row.contains("folded thread"))
            .unwrap_or_else(|| panic!("folded thread missing from picker:\n{}", rows.join("\n")));
        let open_row = picker_rows
            .iter()
            .find(|row| row.contains("open thread"))
            .unwrap_or_else(|| panic!("open thread missing from picker:\n{}", rows.join("\n")));

        let folded_prefix = folded_row.split("folded thread").next().unwrap();
        let open_prefix = open_row.split("open thread").next().unwrap();
        assert!(
            folded_prefix.contains('+'),
            "folded thread should be marked with `+`, got: {folded_row:?}"
        );
        assert!(
            !open_prefix.contains('+'),
            "unfolded thread must not be marked with `+`, got: {open_row:?}"
        );

        // Dismiss picker and verify filtering by `%flags +` lands on the folded thread.
        assert!(harness.send_keys(&mut app, "<esc><space>mRJ%flags +<ret>").await?);
        assert_eq!(focused_cursor_line(&app), 0);

        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn focused_review_box_supports_direct_and_space_shortcuts() -> anyhow::Result<()> {
        let repo = GitRepoFixture::new()?;
        repo.write_file("alpha.rs", "alpha\nbeta\ngamma\n")?;
        repo.write_file("beta.rs", "first\nsecond\n")?;
        repo.commit_all("initial")?;
        let _cwd = CwdGuard::enter(repo.path()).await?;

        let mut app = AppBuilder::new()
            .with_file(repo.file("beta.rs"), None)
            .build()?;
        let mut harness = AppTestHarness::new();
        assert!(harness.send_keys(&mut app, "<space>mRcbeta note<C-s>").await?);

        let open_alpha = format!(":open {}<ret>", repo.file("alpha.rs").display());
        assert!(harness.send_keys(&mut app, &open_alpha).await?);
        assert!(harness.send_keys(&mut app, "<space>mRcalpha one<C-s>").await?);
        place_cursor(&mut app, 2);
        assert!(harness.send_keys(&mut app, "<space>mRcalpha three<C-s>").await?);
        let three_id = app
            .editor
            .diff
            .reviews
            .iter()
            .find(|t| t.draft.as_deref() == Some("alpha three"))
            .unwrap()
            .id;
        // Give `three_id` a prior message so `D` proves whole-thread deletion.
        app.editor
            .diff
            .reviews
            .get_mut(three_id)
            .unwrap()
            .messages
            .push(helix_view::review::Message {
                role: helix_view::review::Role::User,
                text: "earlier question".into(),
                created_at: std::time::SystemTime::now(),
            });

        // Unfocused on code: `D` does not delete the thread on this line.
        assert!(app.editor.diff.reviews.focused.is_none());
        assert!(harness.send_keys(&mut app, "D").await?);
        assert!(app.editor.diff.reviews.get(three_id).is_some());

        // Focus `alpha three` box: `t` and `Space t` fold and unfold it while keeping focus.
        assert!(harness.send_keys(&mut app, "j").await?);
        assert_eq!(app.editor.diff.reviews.focused, Some(three_id));
        assert!(harness.send_keys(&mut app, "t").await?);
        assert!(app.editor.diff.reviews.get(three_id).unwrap().collapsed);
        assert!(harness.send_keys(&mut app, "<space>t").await?);
        assert!(!app.editor.diff.reviews.get(three_id).unwrap().collapsed);

        // `Space c` opens the reply composer on the focused thread.
        assert!(harness.send_keys(&mut app, "<space>cfollowup<C-s>").await?);
        assert_eq!(
            app.editor.diff.reviews.get(three_id).unwrap().draft.as_deref(),
            Some("followup")
        );
        // Re-focus `three_id` (`C-s` closed the composer and returned to the code line).
        assert!(harness.send_keys(&mut app, "j").await?);
        assert_eq!(app.editor.diff.reviews.focused, Some(three_id));

        // `Space j` opens this file's comment picker and jumps to `alpha one`.
        assert!(harness.send_keys(&mut app, "<space>jalpha one<ret>").await?);
        assert_eq!(focused_file_name(&app), "alpha.rs");
        assert_eq!(focused_cursor_line(&app), 0);
        assert!(app.editor.diff.reviews.focused.is_some());

        // `J` opens the all-comments picker and jumps to `beta.rs`, and `Space J` jumps back.
        assert!(harness.send_keys(&mut app, "Jbeta note<ret>").await?);
        assert_eq!(focused_file_name(&app), "beta.rs");
        let beta_id = app.editor.diff.reviews.focused.unwrap();
        assert!(harness.send_keys(&mut app, "<space>Jalpha one<ret>").await?);
        assert_eq!(focused_file_name(&app), "alpha.rs");
        assert!(harness.send_keys(&mut app, "<space>Jbeta note<ret>").await?);
        assert_eq!(app.editor.diff.reviews.focused, Some(beta_id));

        // `S` and `Space S` trigger send-all (not `split_selection` / workspace symbol picker).
        let ids: Vec<_> = app.editor.diff.reviews.iter().map(|t| t.id).collect();
        for id in ids {
            if let Some(thread) = app.editor.diff.reviews.get_mut(id) {
                thread.draft = None;
            }
        }
        assert!(harness.send_keys(&mut app, "S").await?);
        assert_eq!(
            app.editor.get_status().map(|(msg, _)| msg.as_ref()),
            Some("No drafts to send")
        );
        assert!(harness.send_keys(&mut app, "<space>S").await?);
        assert_eq!(
            app.editor.get_status().map(|(msg, _)| msg.as_ref()),
            Some("No drafts to send")
        );

        // `Space h` hides review boxes and clears focus.
        assert!(harness.send_keys(&mut app, "<space>h").await?);
        assert!(app.editor.diff.reviews.hidden);
        assert!(app.editor.diff.reviews.focused.is_none());

        // Show boxes again, jump back to `three_id`, and `Space D` deletes the whole thread.
        assert!(harness.send_keys(&mut app, "<space>mRh").await?);
        assert!(harness.send_keys(&mut app, "<space>mRJearlier question<ret>").await?);
        assert_eq!(app.editor.diff.reviews.focused, Some(three_id));
        assert!(harness.send_keys(&mut app, "<space>D").await?);
        assert!(app.editor.diff.reviews.get(three_id).is_none());
        assert!(app.editor.diff.reviews.focused.is_none());

        // Add another thread and verify bare `D` also deletes the whole focused thread.
        assert!(harness.send_keys(&mut app, "<space>mRctemp note<C-s>jD").await?);
        assert!(app.editor.diff.reviews.focused.is_none());

        // Outside a focused box, `J` still joins lines, `t` still runs find_till_char,
        // and `Space c` still toggles code comments.
        place_cursor(&mut app, 0);
        assert!(harness.send_keys(&mut app, "tp").await?);
        let view = app.editor.tree.get(app.editor.tree.focus);
        let doc = app.editor.document(view.doc).unwrap();
        let col = doc.selection(view.id).primary().cursor(doc.text().slice(..));
        assert_eq!(col, 1, "`t` on code should move till `p` in `alpha`");
        assert!(harness.send_keys(&mut app, "J").await?);
        let doc = app.editor.document(app.editor.tree.get(app.editor.tree.focus).doc).unwrap();
        assert_eq!(doc.text().line(0).to_string(), "alpha beta\n");
        assert!(harness.send_keys(&mut app, "<space>c").await?);
        let doc = app.editor.document(app.editor.tree.get(app.editor.tree.focus).doc).unwrap();
        assert_eq!(doc.text().line(0).to_string(), "// alpha beta\n");

        harness.close(&mut app).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn copy_thread_uuid_with_space_m_r_y_and_space_y() -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), "alpha\nbeta\n")?;
        let mut app = AppBuilder::new().with_file(file.path(), None).build()?;
        let mut harness = AppTestHarness::new();

        let read_clipboard = |app: &Application| -> Vec<String> {
            app.editor
                .registers
                .read('+', &app.editor)
                .map(|values| values.map(|value| value.to_string()).collect())
                .unwrap_or_default()
        };

        assert!(harness.send_keys(&mut app, "<space>mRcfirst draft<C-s>").await?);
        let id = app.editor.diff.reviews.iter().next().unwrap().id;

        // Before the thread has been sent, there is no conversation UUID yet.
        assert!(harness.send_keys(&mut app, "<space>mRY").await?);
        assert_eq!(
            app.editor.get_status().map(|(msg, _)| msg.as_ref()),
            Some("This thread has no conversation id yet")
        );

        let uuid = "11111111-2222-3333-4444-555555555555";
        app.editor
            .diff
            .reviews
            .get_mut(id)
            .unwrap()
            .agent_session = Some(uuid.to_string());

        // `Space m R Y` copies the thread UUID even from the code line.
        assert!(app.editor.diff.reviews.focused.is_none());
        assert!(harness.send_keys(&mut app, "<space>mRY").await?);
        assert_eq!(read_clipboard(&app), vec![uuid.to_string()]);
        assert!(app.editor.diff.reviews.get(id).unwrap().id_marked);

        // Outside a focused box, `Space Y` yanks the main selection instead.
        app.editor.diff.reviews.get_mut(id).unwrap().id_marked = false;
        assert!(harness.send_keys(&mut app, "w<space>Y").await?);
        assert_ne!(read_clipboard(&app), vec![uuid.to_string()]);
        assert!(!app.editor.diff.reviews.get(id).unwrap().id_marked);

        // Focused on the review box, `Space Y` copies the thread UUID and keeps focus.
        assert!(harness.send_keys(&mut app, "j<space>Y").await?);
        assert_eq!(app.editor.diff.reviews.focused, Some(id));
        assert_eq!(read_clipboard(&app), vec![uuid.to_string()]);
        assert!(app.editor.diff.reviews.get(id).unwrap().id_marked);

        harness.close(&mut app).await?;
        Ok(())
    }
}
