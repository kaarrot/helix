use std::{
    io::{Seek, SeekFrom, Write},
    time::Duration,
};

use anyhow::bail;
use helix_core::{diagnostic::Severity, Transaction};
use helix_term::{application::Application, config::Config};
use helix_view::{current, current_ref, doc};
use tempfile::NamedTempFile;

use super::*;

fn config_with_auto_reload(auto_reload: bool) -> Config {
    let mut config = test_config();
    config.editor.auto_reload = auto_reload;
    config
}

fn current_text(app: &Application) -> String {
    doc!(app.editor).text().to_string()
}

fn overwrite_file(file: &mut NamedTempFile, content: &str) -> anyhow::Result<()> {
    let file = file.as_file_mut();
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(content.as_bytes())?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

fn overwrite_until_newer(
    app: &Application,
    file: &mut NamedTempFile,
    content: &str,
) -> anyhow::Result<()> {
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(20));
        overwrite_file(file, content)?;

        let (_, doc) = current_ref!(app.editor);
        if doc.has_newer_file_on_disk()? {
            return Ok(());
        }
    }

    bail!("external file write did not produce a newer mtime")
}

/// Runs the event loop until `condition` holds or five seconds pass, with no
/// input and no idle timeouts: an editor nobody is typing into. (Under the
/// `integration` feature the loop re-arms the idle timer after every event,
/// which a real editor only does on input.)
async fn run_until(
    app: &mut Application,
    description: &str,
    condition: impl Fn(&Application) -> bool,
) -> anyhow::Result<()> {
    let (_input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut input = tokio_stream::wrappers::UnboundedReceiverStream::new(input_rx);
    for _ in 0..25 {
        if condition(app) {
            return Ok(());
        }
        app.editor.clear_idle_timer();
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            app.event_loop_until_idle(&mut input),
        )
        .await;
    }
    if condition(app) {
        return Ok(());
    }
    bail!(
        "timed out waiting for {description}; status: {:?}",
        app.editor.get_status()
    )
}

async fn close_app(app: &mut Application) -> anyhow::Result<()> {
    let errs = app.close().await;
    if !errs.is_empty() {
        bail!("error closing app: {errs:?}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_reload_enabled_reloads_current_buffer_on_idle() -> anyhow::Result<()> {
    let mut file = temp_file_with_contents("before\n")?;
    let mut app = AppBuilder::new()
        .with_config(config_with_auto_reload(true))
        .with_file(file.path(), None)
        .build()?;

    overwrite_until_newer(&app, &mut file, "after\n")?;
    app.handle_idle_timeout().await;

    assert_eq!("after\n", current_text(&app));
    assert!(!app.editor.is_err(), "error: {:?}", app.editor.get_status());

    close_app(&mut app).await
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_reload_disabled_keeps_current_buffer_on_idle() -> anyhow::Result<()> {
    let mut file = temp_file_with_contents("before\n")?;
    let mut app = AppBuilder::new()
        .with_config(config_with_auto_reload(false))
        .with_file(file.path(), None)
        .build()?;

    overwrite_until_newer(&app, &mut file, "after\n")?;
    app.handle_idle_timeout().await;

    assert_eq!("before\n", current_text(&app));

    close_app(&mut app).await
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_reload_warns_and_keeps_unsaved_buffer() -> anyhow::Result<()> {
    let mut file = temp_file_with_contents("before\n")?;
    let mut app = AppBuilder::new()
        .with_config(config_with_auto_reload(true))
        .with_file(file.path(), None)
        .build()?;

    {
        let (view, doc) = current!(app.editor);
        let selection = doc.selection(view.id).clone();
        let transaction = Transaction::change_by_selection(doc.text(), &selection, |_| {
            (0, 0, Some("local ".into()))
        });
        doc.apply(&transaction, view.id);
    }

    overwrite_until_newer(&app, &mut file, "after\n")?;
    app.handle_idle_timeout().await;

    assert_eq!("local before\n", current_text(&app));
    let (status, severity) = app.editor.get_status().unwrap();
    assert_eq!(&Severity::Warning, severity);
    assert!(status.contains(":reload"));

    close_app(&mut app).await
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_reload_ignores_nonexistent_mapped_path() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("missing.md");
    assert!(!path.exists());

    let mut app = AppBuilder::new()
        .with_config(config_with_auto_reload(true))
        .with_file(&path, None)
        .build()?;

    app.handle_idle_timeout().await;

    assert!(!app.editor.is_err(), "error: {:?}", app.editor.get_status());

    close_app(&mut app).await
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_reload_notices_a_change_made_while_idle() -> anyhow::Result<()> {
    let mut file = temp_file_with_contents("before\n")?;
    let mut app = AppBuilder::new()
        .with_config(config_with_auto_reload(true))
        .with_file(file.path(), None)
        .build()?;

    // The pause after the last keypress has passed before the file changes,
    // and no key follows it.
    app.handle_idle_timeout().await;
    overwrite_until_newer(&app, &mut file, "after\n")?;

    run_until(&mut app, "the reload", |app| current_text(app) == "after\n").await?;
    assert!(!app.editor.is_err(), "error: {:?}", app.editor.get_status());

    close_app(&mut app).await
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_reload_warns_about_a_change_made_while_idle() -> anyhow::Result<()> {
    let mut file = temp_file_with_contents("before\n")?;
    let mut app = AppBuilder::new()
        .with_config(config_with_auto_reload(true))
        .with_file(file.path(), None)
        .build()?;

    {
        let (view, doc) = current!(app.editor);
        let selection = doc.selection(view.id).clone();
        let transaction = Transaction::change_by_selection(doc.text(), &selection, |_| {
            (0, 0, Some("local ".into()))
        });
        doc.apply(&transaction, view.id);
    }
    app.handle_idle_timeout().await;
    let warned = |app: &Application| {
        app.editor.get_status().is_some_and(|(status, severity)| {
            *severity == Severity::Warning && status.contains(":reload")
        })
    };
    assert!(!warned(&app), "nothing has changed on disk yet");

    overwrite_until_newer(&app, &mut file, "after\n")?;

    run_until(&mut app, "the warning", warned).await?;
    assert_eq!("local before\n", current_text(&app));

    close_app(&mut app).await
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_reload_reloads_when_replaced_with_older_mtime() -> anyhow::Result<()> {
    let mut file = temp_file_with_contents("before\n")?;
    let mut app = AppBuilder::new()
        .with_config(config_with_auto_reload(true))
        .with_file(file.path(), None)
        .build()?;

    overwrite_file(&mut file, "restored backup\n")?;
    let older = std::time::SystemTime::now() - Duration::from_secs(3600);
    file.as_file().set_modified(older)?;

    app.handle_idle_timeout().await;

    assert_eq!("restored backup\n", current_text(&app));
    assert!(!app.editor.is_err(), "error: {:?}", app.editor.get_status());

    close_app(&mut app).await
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_reload_warns_and_save_blocks_when_file_deleted_on_disk() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("ephemeral.txt");
    std::fs::write(&path, "original\n")?;

    let mut app = AppBuilder::new()
        .with_config(config_with_auto_reload(true))
        .with_file(&path, None)
        .build()?;

    std::fs::remove_file(&path)?;
    app.handle_idle_timeout().await;

    let (status, severity) = app.editor.get_status().expect("expected deletion warning");
    assert_eq!(&Severity::Warning, severity);
    assert!(status.contains("deleted"), "unexpected warning: {status}");

    // Plain save without force must refuse to silently recreate the deleted file.
    let save_future = {
        let (_, doc) = current!(app.editor);
        doc.save(None::<std::path::PathBuf>, false)?
    };
    let err = save_future.await.unwrap_err();
    assert!(
        err.to_string().contains("deleted"),
        "expected deletion save guard error, got: {err}"
    );
    assert!(!path.exists(), "plain save should not recreate deleted file");

    close_app(&mut app).await
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_save_refuses_older_mtime_external_restore() -> anyhow::Result<()> {
    let mut file = temp_file_with_contents("before\n")?;
    let mut app = AppBuilder::new()
        .with_config(config_with_auto_reload(false))
        .with_file(file.path(), None)
        .build()?;

    overwrite_file(&mut file, "backup\n")?;
    let older = std::time::SystemTime::now() - Duration::from_secs(3600);
    file.as_file().set_modified(older)?;

    let save_future = {
        let (_, doc) = current!(app.editor);
        doc.save(None::<std::path::PathBuf>, false)?
    };
    let err = save_future.await.unwrap_err();
    assert!(
        err.to_string().contains("modified by an external process"),
        "expected external modification error, got: {err}"
    );
    assert_eq!("backup\n", std::fs::read_to_string(file.path())?);

    close_app(&mut app).await
}
