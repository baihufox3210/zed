use super::*;

const PATCH: &str = "diff --git a/example.txt b/example.txt\n--- a/example.txt\n+++ b/example.txt\n@@ -1 +1 @@\n-before\n+after\n";

fn checkout() -> Result<(tempfile::TempDir, PatchService)> {
    let directory = tempfile::tempdir()?;
    let output = run_command(
        Command::new("git")
            .arg("init")
            .arg("--quiet")
            .arg(directory.path()),
    )?;
    ensure!(output.status.success(), "Git init failed");
    fs::create_dir(directory.path().join("patches"))?;
    fs::write(
        directory.path().join("patches/manifest.json"),
        "{\"patches\":[]}",
    )?;
    fs::write(directory.path().join("example.txt"), "before\n")?;
    let service = PatchService::open(directory.path())?;
    Ok((directory, service))
}

fn metadata() -> Patch {
    Patch {
        id: "example".into(),
        name: "Example".into(),
        description: "A test patch".into(),
        category: "Other".into(),
        source: String::new(),
        sha256: String::new(),
        enabled: false,
        rebuild_required: false,
        base: None,
    }
}

fn register(service: &PatchService, content: &str) -> Result<()> {
    let source = service.root.join("input.patch");
    fs::write(&source, content)?;
    service.register(&source, metadata())
}

fn first(service: &PatchService) -> Result<PatchState> {
    service
        .list()?
        .into_iter()
        .next()
        .context("Missing test patch")
}

#[test]
fn registration_activation_application_and_revert_are_separate() -> Result<()> {
    let (_directory, service) = checkout()?;
    register(&service, PATCH)?;
    assert_eq!(
        fs::read_to_string(service.root.join("example.txt"))?,
        "before\n"
    );
    assert!(!first(&service)?.patch.enabled);
    assert!(service.apply("example", false).is_err());
    service.set_enabled("example", true)?;
    assert_eq!(first(&service)?.compatibility, Compatibility::Compatible);
    service.apply("example", false)?;
    let state = first(&service)?;
    assert_eq!(state.compatibility, Compatibility::AlreadyApplied);
    assert!(state.rebuild_required);
    assert!(service.apply("example", false).is_err());
    service.set_enabled("example", false)?;
    assert_eq!(
        first(&service)?.compatibility,
        Compatibility::AlreadyApplied
    );
    service.apply("example", true)?;
    assert_eq!(
        fs::read_to_string(service.root.join("example.txt"))?,
        "before\n"
    );
    assert!(first(&service)?.rebuild_required);
    service.remove("example")?;
    assert!(service.list()?.is_empty());
    Ok(())
}

#[test]
fn conflicting_edits_are_preserved() -> Result<()> {
    let (_directory, service) = checkout()?;
    register(&service, PATCH)?;
    service.set_enabled("example", true)?;
    fs::write(service.root.join("example.txt"), "user changes\n")?;
    assert_eq!(first(&service)?.compatibility, Compatibility::Conflict);
    assert!(service.apply("example", false).is_err());
    assert!(service.apply("example", true).is_err());
    assert_eq!(
        fs::read_to_string(service.root.join("example.txt"))?,
        "user changes\n"
    );
    Ok(())
}

#[test]
fn preview_uses_snapshots_before_and_after_application() -> Result<()> {
    let (_directory, service) = checkout()?;
    register(&service, PATCH)?;
    for applied in [false, true] {
        if applied {
            service.set_enabled("example", true)?;
            service.apply("example", false)?;
        }
        let preview = service.preview("example")?;
        let pair = preview.pairs.first().context("Missing diff pair")?;
        let [before, after] = pair;
        assert_eq!(fs::read_to_string(before)?, "before\n");
        assert_eq!(fs::read_to_string(after)?, "after\n");
        assert_eq!(
            fs::read_to_string(service.root.join("example.txt"))?,
            if applied { "after\n" } else { "before\n" }
        );
    }
    Ok(())
}

#[test]
fn malformed_duplicate_and_incompatible_registrations_fail() -> Result<()> {
    let (_directory, service) = checkout()?;
    assert!(register(&service, "not a patch").is_err());
    assert!(service.list()?.is_empty());
    fs::write(service.root.join("example.txt"), "conflict\n")?;
    assert!(register(&service, PATCH).is_err());
    fs::write(service.root.join("example.txt"), "before\n")?;
    register(&service, PATCH)?;
    assert!(register(&service, PATCH).is_err());
    assert_eq!(service.list()?.len(), 1);
    Ok(())
}

#[test]
fn changed_patch_content_is_reported_and_cannot_apply() -> Result<()> {
    let (_directory, service) = checkout()?;
    register(&service, PATCH)?;
    fs::write(service.root.join("patches/example.patch"), "tampered")?;
    let state = first(&service)?;
    assert_eq!(state.compatibility, Compatibility::Conflict);
    assert!(state.validation.contains("SHA-256 mismatch"));
    assert!(service.apply("example", false).is_err());
    Ok(())
}

#[test]
fn rejects_unsafe_paths_and_metadata() -> Result<()> {
    let (_directory, service) = checkout()?;
    assert!(register(&service, &PATCH.replace("example.txt", "../example.txt")).is_err());
    assert!(register(&service, &PATCH.replace("example.txt", ".git/config")).is_err());
    assert!(
        register(
            &service,
            &PATCH.replace("example.txt", "patches/manifest.json")
        )
        .is_err()
    );
    let mut unicode_metadata = metadata();
    unicode_metadata.name = "補".repeat(200);
    assert!(validate_metadata(&unicode_metadata).is_ok());
    unicode_metadata.name.push('丁');
    assert!(validate_metadata(&unicode_metadata).is_err());
    for id in ["", "../escape", "Example", "with spaces"] {
        let mut patch = metadata();
        patch.id = id.into();
        assert!(validate_metadata(&patch).is_err());
    }
    Ok(())
}

#[test]
fn concurrent_services_do_not_lose_manifest_changes() -> Result<()> {
    let (_directory, service) = checkout()?;
    register(&service, PATCH)?;
    let other = service.clone();
    let thread = std::thread::spawn(move || other.set_enabled("example", true));
    for _ in 0..10 {
        assert_eq!(service.list()?.len(), 1);
    }
    thread
        .join()
        .map_err(|_| anyhow::anyhow!("Service thread panicked"))??;
    assert!(first(&service)?.patch.enabled);
    Ok(())
}

#[test]
fn built_in_patch_validates_previews_reverts_and_reapplies() -> Result<()> {
    let (_directory, service) = checkout()?;
    let sources = [
        (
            "crates/diagnostics/src/buffer_diagnostics.rs",
            include_str!("../../diagnostics/src/buffer_diagnostics.rs"),
        ),
        (
            "crates/diagnostics/src/diagnostic_renderer.rs",
            include_str!("../../diagnostics/src/diagnostic_renderer.rs"),
        ),
        (
            "crates/diagnostics/src/diagnostics.rs",
            include_str!("../../diagnostics/src/diagnostics.rs"),
        ),
        (
            "crates/diagnostics/src/diagnostics_tests.rs",
            include_str!("../../diagnostics/src/diagnostics_tests.rs"),
        ),
        (
            "crates/editor/src/hover_popover.rs",
            include_str!("../../editor/src/hover_popover.rs"),
        ),
    ];
    for (path, content) in sources {
        let destination = service.root.join(path);
        fs::create_dir_all(destination.parent().context("Missing parent")?)?;
        fs::write(destination, content)?;
    }
    fs::write(
        service.root.join("patches/manifest.json"),
        include_str!("../../../patches/manifest.json"),
    )?;
    fs::write(
        service.root.join("patches/diagnostic-copy-with-code.patch"),
        include_str!("../../../patches/diagnostic-copy-with-code.patch"),
    )?;
    let id = "diagnostic-copy-with-code";
    let compatibility = || -> Result<Compatibility> {
        Ok(service
            .list()?
            .into_iter()
            .find(|status| status.patch.id == id)
            .context("Missing built-in patch")?
            .compatibility)
    };
    assert_eq!(compatibility()?, Compatibility::AlreadyApplied);
    let preview = service.preview(id)?;
    assert_eq!(preview.pairs.len(), sources.len());
    service.apply(id, true)?;
    assert_eq!(compatibility()?, Compatibility::Compatible);
    service.apply(id, false)?;
    assert_eq!(compatibility()?, Compatibility::AlreadyApplied);
    for (path, content) in sources {
        assert_eq!(fs::read_to_string(service.root.join(path))?, content);
    }
    Ok(())
}

#[test]
fn removing_registration_preserves_source_and_allows_reregistration() -> Result<()> {
    let (_directory, service) = checkout()?;
    register(&service, PATCH)?;
    service.set_enabled("example", true)?;
    service.apply("example", false)?;
    service.remove("example")?;
    assert!(service.list()?.is_empty());
    assert_eq!(
        fs::read_to_string(service.root.join("example.txt"))?,
        "after\n"
    );
    register(&service, PATCH)?;
    assert_eq!(
        first(&service)?.compatibility,
        Compatibility::AlreadyApplied
    );
    fs::write(service.root.join("patches/example.patch"), "invalid")?;
    assert_eq!(first(&service)?.compatibility, Compatibility::Conflict);
    service.remove("example")?;
    assert!(service.list()?.is_empty());
    assert_eq!(
        fs::read_to_string(service.root.join("example.txt"))?,
        "after\n"
    );
    Ok(())
}

#[test]
fn updating_patch_preserves_source_and_rejects_applied_or_duplicate_versions() -> Result<()> {
    let (_directory, service) = checkout()?;
    register(&service, PATCH)?;
    let replacement = service.root.join("replacement.patch");
    fs::write(&replacement, PATCH.replace("+after", "+updated"))?;
    service.update("example", &replacement)?;
    assert_eq!(
        fs::read_to_string(service.root.join("example.txt"))?,
        "before\n"
    );
    assert!(service.update("example", &replacement).is_err());
    service.set_enabled("example", true)?;
    service.apply("example", false)?;
    assert_eq!(
        fs::read_to_string(service.root.join("example.txt"))?,
        "updated\n"
    );
    fs::write(&replacement, PATCH)?;
    assert!(service.update("example", &replacement).is_err());
    service.apply("example", true)?;
    service.update("example", &replacement)?;
    assert_eq!(first(&service)?.compatibility, Compatibility::Compatible);
    Ok(())
}

#[test]
fn header_detection_ignores_hunk_content() {
    assert!(is_unsupported_header("new file mode 120000"));
    assert!(is_unsupported_header("index 1234567..89abcde 160000"));
    assert!(is_unsupported_header("GIT binary patch"));
    assert!(!is_unsupported_header("+    // new file mode 120000"));
    assert!(!is_unsupported_header("new file mode 100644"));
    assert!(!is_unsupported_header("index 1234567..89abcde 100644"));
}

#[test]
fn hunks_mentioning_special_modes_are_text_changes() -> Result<()> {
    let (_directory, service) = checkout()?;
    register(&service, &PATCH.replace("+after", "+mode 120000"))?;
    assert_eq!(first(&service)?.compatibility, Compatibility::Compatible);
    Ok(())
}

#[test]
fn renames_report_both_paths() -> Result<()> {
    let (_directory, service) = checkout()?;
    register(
        &service,
        "diff --git a/example.txt b/renamed.txt\nsimilarity index 100%\nrename from example.txt\nrename to renamed.txt\n",
    )?;
    let state = first(&service)?;
    assert_eq!(state.compatibility, Compatibility::Compatible);
    assert_eq!(state.affected_files, ["example.txt", "renamed.txt"]);
    assert!(
        register(
            &service,
            "diff --git a/example.txt b/patches/x.txt\nsimilarity index 100%\nrename from example.txt\nrename to patches/x.txt\n",
        )
        .is_err()
    );
    let (_directory, service) = checkout()?;
    assert!(
        register(
            &service,
            "diff --git a/patches/manifest.json b/moved.json\nsimilarity index 100%\nrename from patches/manifest.json\nrename to moved.json\n",
        )
        .is_err()
    );
    Ok(())
}

fn commit_all(service: &PatchService) -> Result<()> {
    for arguments in [
        &["add", "-A"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--quiet",
            "-m",
            "base",
        ][..],
    ] {
        git_output(&service.root, arguments)?;
    }
    Ok(())
}

#[test]
fn regenerate_tracks_source_changes_and_reports_outdated_patches() -> Result<()> {
    let (_directory, service) = checkout()?;
    commit_all(&service)?;
    register(&service, PATCH)?;
    assert!(service.regenerate("example", None, &[]).is_err());
    service.set_enabled("example", true)?;
    service.apply("example", false)?;
    assert!(service.regenerate("example", Some("HEAD"), &[])?);
    let state = first(&service)?;
    assert_eq!(state.patch.base.as_deref(), Some("HEAD"));
    assert_eq!(state.compatibility, Compatibility::AlreadyApplied);
    assert!(!state.outdated);

    fs::write(service.root.join("example.txt"), "after\nmore\n")?;
    let state = first(&service)?;
    assert_eq!(state.compatibility, Compatibility::Conflict);
    assert!(state.outdated);
    assert!(state.validation.contains("Outdated"));

    assert!(service.regenerate("example", None, &[])?);
    let state = first(&service)?;
    assert_eq!(state.compatibility, Compatibility::AlreadyApplied);
    assert!(!state.outdated);
    assert!(fs::read_to_string(service.root.join("patches/example.patch"))?.contains("+more"));
    assert!(!service.regenerate("example", None, &[])?);

    service.apply("example", true)?;
    let state = first(&service)?;
    assert_eq!(state.compatibility, Compatibility::Compatible);
    assert!(!state.outdated);
    assert_eq!(
        fs::read_to_string(service.root.join("example.txt"))?,
        "before\n"
    );
    Ok(())
}

#[test]
fn regenerate_rejects_unsafe_inputs() -> Result<()> {
    let (_directory, service) = checkout()?;
    fs::write(service.root.join("other.txt"), "one\n")?;
    commit_all(&service)?;
    register(&service, PATCH)?;
    service.set_enabled("example", true)?;
    service.apply("example", false)?;
    assert!(
        service
            .regenerate("example", Some("--output=x"), &[])
            .is_err()
    );
    assert!(service.regenerate("example", Some("missing"), &[]).is_err());
    assert!(
        service
            .regenerate("example", Some("HEAD"), &["../escape".into()])
            .is_err()
    );
    fs::write(service.root.join("untracked.txt"), "new\n")?;
    assert!(
        service
            .regenerate("example", Some("HEAD"), &["untracked.txt".into()])
            .is_err()
    );

    let source = service.root.join("other.patch");
    fs::write(
        &source,
        "diff --git a/other.txt b/other.txt\n--- a/other.txt\n+++ b/other.txt\n@@ -1 +1 @@\n-one\n+two\n",
    )?;
    let mut other = metadata();
    other.id = "other".into();
    service.register(&source, other)?;
    service.set_enabled("other", true)?;
    service.apply("other", false)?;
    let error = service
        .regenerate("example", Some("HEAD"), &["other.txt".into()])
        .err()
        .context("Overlapping regeneration succeeded")?;
    assert!(format!("{error:#}").contains("also changed by patch other"));
    assert!(service.regenerate("example", Some("HEAD"), &[])?);
    Ok(())
}
