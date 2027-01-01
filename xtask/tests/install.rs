//! The installer assets, checked as what they are: shell and units a
//! machine runs as root.
//!
//! `xtask/src/release.rs` proves the *names* a publish uploads. This
//! proves the *files* behind those names exist, parse, and agree with each
//! other — the installer and the host unit have to name the same
//! configuration file, because one writes it and the other reads it, and a
//! disagreement between them is a machine that enrols and then fails to
//! start.

use std::path::{Path, PathBuf};
use std::process::Command;

use flyco_core::release::{ASSETS, CLAUDE_MANAGED_DIR, HOST_UNIT, INSTALLER, UNIT};

/// Where the assets live, relative to this crate.
fn install_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("install")
}

/// Reads one published asset out of the repository.
fn asset(name: &str) -> String {
    let path = install_dir().join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is published but not in the repository: {error}",
            path.display()
        )
    })
}

/// The value of a `name=value` assignment in the installer, with any
/// `${...}` default expansion left as written.
fn assignment(script: &str, name: &str) -> String {
    let prefix = format!("{name}=");
    script
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("the installer assigns `{name}`"))
        .to_owned()
}

#[test]
fn every_published_asset_is_a_file_in_the_repository() {
    for published in ASSETS {
        assert!(
            !asset(published.name).is_empty(),
            "{} is empty",
            published.name
        );
    }
}

#[test]
fn the_installer_is_a_shell_script_the_shell_accepts() {
    let status = Command::new("/bin/sh")
        .arg("-n")
        .arg(install_dir().join(INSTALLER.name))
        .status()
        .expect("running `sh -n`");

    assert!(status.success(), "`sh -n {}` failed", INSTALLER.name);
}

#[test]
fn the_installer_enrols_a_host_from_the_one_line_the_wizard_prints() {
    let script = asset(INSTALLER.name);

    // `sh -s -- host enroll fh_…`: the two words the control plane's command
    // template writes, dispatched in that order.
    assert!(
        script.contains("host)"),
        "the installer dispatches on `host`"
    );
    assert!(
        script.contains(r#"= "enroll" ] || usage"#),
        "`host` takes exactly the `enroll` subcommand: {script}"
    );
    assert!(
        script.contains("flycod\" host enroll"),
        "the enrollment runs `flycod host enroll`: {script}"
    );
    for flag in ["--token", "--control-plane", "--volume-root", "--config"] {
        assert!(
            script.contains(flag),
            "`flycod host enroll` is passed {flag}: {script}"
        );
    }
}

#[test]
fn enrolling_installs_podman_the_flyco_user_and_the_host_unit() {
    let script = asset(INSTALLER.name);

    assert!(
        script.contains(
            "apt-get install --yes --no-install-recommends podman uidmap dbus-user-session"
        ),
        "Podman is installed from apt when the machine has none: {script}"
    );
    assert!(
        script.contains("command -v podman >/dev/null 2>&1"),
        "and only when the machine has none: {script}"
    );
    assert!(
        script.contains("--add-subuids") && script.contains("--add-subgids"),
        "rootless Podman needs subordinate id ranges: {script}"
    );
    assert!(
        script.contains("loginctl enable-linger"),
        "the flyco user's systemd instance has to outlive a login: {script}"
    );
    assert!(
        script.contains(&format!("install_unit {}", HOST_UNIT.name)),
        "the host unit is installed: {script}"
    );
    assert!(
        script.contains("systemctl enable --now flycod-host.service"),
        "and started: {script}"
    );
}

#[test]
fn a_session_image_is_still_built_by_the_bare_installer() {
    let script = asset(INSTALLER.name);

    assert!(
        script.contains(r#""") install_session ;;"#),
        "an argument-less run is the cloud image cloud-init builds: {script}"
    );
    assert!(
        script.contains("image-runtime)"),
        "the Containerfile builds the cached base runtime layer via `image-runtime`: {script}"
    );
    assert!(
        script.contains(&format!("install_unit {}", UNIT.name)),
        "which installs the session unit: {script}"
    );
}

/// The installer writes the configuration; the unit reads it. One path.
#[test]
fn the_installer_and_the_host_unit_name_the_same_configuration() {
    let script = asset(INSTALLER.name);
    let directory = assignment(&script, "host_config_dir");
    let configured = assignment(&script, "host_config");

    assert_eq!(configured, "$host_config_dir/host.toml");
    let path = format!("{directory}/host.toml");

    let unit = asset(HOST_UNIT.name);
    assert!(
        unit.contains(&format!(
            "ExecStart=/usr/local/bin/flycod host run --config {path}"
        )),
        "the unit runs `flycod host run` against {path}: {unit}"
    );
}

/// The daemon writes Claude Code's managed policy on every start, and the
/// unit runs under `ProtectSystem=strict`. A managed directory the unit does
/// not name is a daemon that exits before it ever reaches its harness, and
/// `Restart=on-failure` turns that into a session stuck at `Cloning` for
/// ever (issue #186).
#[test]
fn the_session_unit_can_write_the_managed_policy_the_daemon_writes() {
    let unit = asset(UNIT.name);
    let writable = unit
        .lines()
        .find_map(|line| line.strip_prefix("ReadWritePaths="))
        .expect("the session unit names its writable paths");

    assert!(
        unit.contains("ProtectSystem=strict"),
        "the rest of the filesystem stays read-only: {unit}"
    );
    assert!(
        writable
            .split_whitespace()
            .any(|path| path == CLAUDE_MANAGED_DIR),
        "{CLAUDE_MANAGED_DIR} is writable: {writable}"
    );

    let script = asset(INSTALLER.name);
    assert!(
        script.contains(CLAUDE_MANAGED_DIR),
        "the installer creates it before the unit runs: {script}"
    );
}

#[test]
fn the_host_unit_runs_as_root_so_the_host_token_can_stay_root_only() {
    let unit = asset(HOST_UNIT.name);

    assert!(unit.contains("User=root"), "{unit}");
    assert!(
        unit.contains("Restart=on-failure"),
        "a revoked host exits 0 and must stay stopped: {unit}"
    );
}

#[test]
fn the_session_installer_pins_and_verifies_native_harnesses_without_sidecar_or_unpinned_scripts() {
    let script = asset(INSTALLER.name);

    assert!(
        script.contains("claude_version="),
        "native claude CLI version is pinned: {script}"
    );
    assert!(
        script.contains("claude_sha256_x64=") && script.contains("claude_sha256_arm64="),
        "native claude CLI carries pinned sha256 digests: {script}"
    );
    assert!(
        script.contains("codex_version="),
        "native codex CLI version is pinned: {script}"
    );
    assert!(
        script.contains("codex_sha256_x64=") && script.contains("codex_sha256_aarch64="),
        "native codex CLI carries pinned sha256 digests: {script}"
    );
    assert!(
        script.contains("agy_version="),
        "native agy CLI version is pinned: {script}"
    );
    assert!(
        script.contains("agy_sha256_x64=") && script.contains("agy_sha256_aarch64="),
        "native agy CLI carries pinned sha256 digests: {script}"
    );
    assert!(
        script.contains("$install_root/agy"),
        "native agy binary is installed and verified: {script}"
    );
    assert!(
        script.contains("/var/lib/flyco/antigravity"),
        "antigravity state and managed config dirs are prepared: {script}"
    );
    assert!(
        script.contains("bun_version="),
        "bun version is pinned: {script}"
    );
    assert!(
        !script.contains("@agentclientprotocol/codex-acp"),
        "external codex-acp bun package must be removed: {script}"
    );
    assert!(
        !script.contains("api.github.com/repos/openai/codex/releases/latest"),
        "unauthenticated per-boot GitHub releases/latest lookup must be removed: {script}"
    );
    assert!(
        !script.contains("oh-my-fish"),
        "unverified oh-my-fish master execution must be removed: {script}"
    );
    assert!(
        !script.contains("/var/lib/flyco/sidecar"),
        "sidecar directory must be removed: {script}"
    );
    assert!(
        script.contains("$install_root/claude"),
        "native claude binary is installed and verified: {script}"
    );
}

/// May ships inside the same release as `flycod`: the installer fetches the
/// versioned archive and its checksum from the control plane, verifies and
/// decompresses it — never a hand-pinned vendor release URL.
#[test]
fn the_session_installer_verifies_the_published_may_archive() {
    let script = asset(INSTALLER.name);

    assert!(
        script.contains("may-linux-x86_64.xz") && script.contains("may-linux-aarch64.xz"),
        "the published May archive names are the release's own: {script}"
    );
    assert!(
        script.contains("$binary_base/$may_artifact.sha256"),
        "the archive's checksum comes from the release: {script}"
    );
    assert!(
        script.contains("$binary_base/$may_artifact?sha256=$expected_may_sha256"),
        "the archive is fetched content-addressed like flycod: {script}"
    );
    assert!(
        script.contains(r#"sha256sum --check "$may_artifact.sha256""#),
        "the archive fails the install if its checksum disagrees: {script}"
    );
    assert!(
        script.contains(r#"xz -dc "$scratch/$may_artifact""#),
        "the xz archive is decompressed before install: {script}"
    );
    assert!(
        !script.contains("github.com/May-Agent/may/releases"),
        "May never comes from a hand-pinned upstream release: {script}"
    );
    assert!(
        !script.contains("may_version="),
        "no fixed May version remains: {script}"
    );
    // The image build predates the upload, so it binds the staged bytes.
    assert!(
        script.contains("FLYCO_MAY_ARCHIVE") && script.contains("FLYCO_MAY_CHECKSUM"),
        "the staged archive is bound for the image build: {script}"
    );
}

/// May's `ui` feature builds its web-ui with bun — the same hash pins the
/// session runtime uses, installed by `build-tools` for the may-build
/// container stage.
#[test]
fn the_build_tools_mode_installs_the_pinned_bun() {
    let script = asset(INSTALLER.name);

    assert!(
        script.contains("build-tools)"),
        "the installer dispatches on `build-tools`: {script}"
    );
    assert!(
        script.contains("install_build_tools"),
        "which installs the shared pinned bun: {script}"
    );
    assert!(
        script.contains("fetch_bun"),
        "the bun fetch is shared with the session runtime: {script}"
    );
}

/// Hosts run containers, never harnesses: enrolling one installs no May.
#[test]
fn a_host_enroll_installs_no_may() {
    let script = asset(INSTALLER.name);
    let host = script
        .split("install_host()")
        .nth(1)
        .expect("install_host exists")
        .split("\n}\n")
        .next()
        .expect("install_host ends");

    assert!(
        !host.contains("install_may"),
        "a host never downloads May: {host}"
    );
}

/// A function's body out of the installer — from `name()` to the closing
/// brace, so a stub harness carries exactly what ships.
fn fn_body(script: &str, name: &str) -> String {
    let body = script
        .split(&format!("{name}()"))
        .nth(1)
        .unwrap_or_else(|| panic!("{name} exists"))
        .split("\n}\n")
        .next()
        .unwrap_or_else(|| panic!("{name} ends"));
    format!("{name}(){body}\n}}")
}

/// The `install_may` body in a harness whose `download`/`sha256sum`/`xz`/
/// `install` log instead of acting — a real fetch's shape, nothing real.
fn stub_harness(install_may: &str, fixture_sha: &str) -> String {
    format!(
        r#"#!/bin/sh
set -eu
scratch="$1"; install_root="$2"; service_root="$3"; artifact="$4"
binary_base="http://fixture.invalid/releases"
download() {{
  echo "DOWNLOAD $1" >> "$scratch/log"
  case "$1" in
    *.sha256) printf '%s  %s
' "{fixture_sha}" "$(basename "$1" .sha256)" > "$2" ;;
    *) printf 'fake-archive' > "$2" ;;
  esac
}}
sha256sum() {{ echo "SHA256SUM $*" >> "$scratch/log"; }}
xz() {{ echo "XZ $*" >> "$scratch/log"; printf 'fake-may-binary'; }}
install() {{ echo "INSTALL $*" >> "$scratch/log"; }}
{install_may}
install_may
"#
    )
}

/// Both architectures fetch their own May archive *by the checksum the
/// release published* — run under a fresh scratch with fixture bytes and
/// stubbed tools (no real download, verify, or install).
#[test]
fn the_may_install_fetches_each_architecture_by_its_published_checksum() {
    let install_may = fn_body(&asset(INSTALLER.name), "install_may");

    let dir = std::env::temp_dir().join(format!("flyco-install-may-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");

    // Fixture bytes: a checksum file whose digest the installer must echo
    // back in the content-addressed fetch, plus stub tools that log
    // instead of downloading/verifying/installing.
    let fixture_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let harness_path = dir.join("harness.sh");
    std::fs::write(&harness_path, stub_harness(&install_may, fixture_sha)).expect("harness script");

    for (artifact, expected) in [
        ("flycod-linux-x86_64", "may-linux-x86_64.xz"),
        ("flycod-linux-aarch64", "may-linux-aarch64.xz"),
    ] {
        let scratch = dir.join(artifact);
        std::fs::create_dir_all(&scratch).expect("arch scratch");
        let status = Command::new("/bin/sh")
            .arg(&harness_path)
            .arg(&scratch)
            .arg(scratch.join("root"))
            .arg(scratch.join("svc"))
            .arg(artifact)
            .status()
            .expect("the harness runs");
        assert!(status.success(), "{artifact}: install_may ran");

        let log = std::fs::read_to_string(scratch.join("log")).expect("the stub log");
        assert!(
            log.contains(&format!(
                "DOWNLOAD http://fixture.invalid/releases/{expected}.sha256"
            )),
            "{artifact}: the checksum comes first:\n{log}"
        );
        assert!(
            log.contains(&format!(
                "DOWNLOAD http://fixture.invalid/releases/{expected}?sha256={fixture_sha}"
            )),
            "{artifact}: the archive is fetched content-addressed by the served checksum:\n{log}"
        );
        assert!(
            log.contains(&format!("SHA256SUM --check {expected}.sha256")),
            "{artifact}: the archive is verified against the checksum:\n{log}"
        );
        assert!(log.contains("XZ -dc"), "{artifact}: decompressed:\n{log}");
        assert!(
            log.contains("-m 0755"),
            "{artifact}: installed executable:\n{log}"
        );
    }

    // The image-build path binds staged bytes instead of downloading.
    let scratch = dir.join("bound");
    std::fs::create_dir_all(&scratch).expect("bound scratch");
    let staged = dir.join("staged");
    std::fs::create_dir_all(&staged).expect("staged dir");
    std::fs::write(staged.join("may-linux-x86_64.xz"), b"staged-archive").expect("staged archive");
    std::fs::write(
        staged.join("may-linux-x86_64.xz.sha256"),
        format!(
            "{fixture_sha}  may-linux-x86_64.xz
"
        ),
    )
    .expect("staged checksum");
    let status = Command::new("/bin/sh")
        .arg(&harness_path)
        .arg(&scratch)
        .arg(scratch.join("root"))
        .arg(scratch.join("svc"))
        .arg("flycod-linux-x86_64")
        .env("FLYCO_MAY_ARCHIVE", staged.join("may-linux-x86_64.xz"))
        .env(
            "FLYCO_MAY_CHECKSUM",
            staged.join("may-linux-x86_64.xz.sha256"),
        )
        .status()
        .expect("the bound run");
    assert!(status.success());
    let log = std::fs::read_to_string(scratch.join("log")).expect("the bound log");
    assert!(
        !log.contains("DOWNLOAD"),
        "staged bytes are bound, never downloaded:\n{log}"
    );
    assert!(
        log.contains("SHA256SUM --check may-linux-x86_64.xz.sha256"),
        "the bound archive is still verified:\n{log}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The ARM64 browser install — only on `flycod-linux-aarch64`, the pinned
/// Chrome for Testing URL, verified before any unzip, and a bad digest
/// stops the run before extraction.
fn arm_browser_harness(install_fn: &str, good_digest: bool) -> String {
    // The harness takes the real pins out of the installer — the test
    // asserts against what the script ships, never a copy.
    format!(
        r#"#!/bin/sh
set -eu
scratch="$1"; artifact="$2"
chrome_arm_version={version}
chrome_arm_sha256={sha}
download() {{
  echo "DOWNLOAD $1" >> "$scratch/log"
  printf 'not-a-real-zip' > "$2"
}}
sha256sum() {{
  line="$(cat)"
  echo "SHA256SUM $* :: $line" >> "$scratch/log"
  {fail}
}}
install() {{ echo "INSTALL $*" >> "$scratch/log"; }}
unzip() {{ echo "UNZIP $*" >> "$scratch/log"; }}
test() {{ [ "$1" = "-x" ] && return 0 || return 1; }}
{install_fn}
install_may_arm_browser
"#,
        install_fn = install_fn,
        version = assignment(&asset(INSTALLER.name), "chrome_arm_version"),
        sha = assignment(&asset(INSTALLER.name), "chrome_arm_sha256"),
        fail = if good_digest { "exit 0" } else { "exit 1" },
    )
}

#[test]
fn the_arm_browser_install_downloads_verifies_then_extracts() {
    let install_fn = fn_body(&asset(INSTALLER.name), "install_may_arm_browser");

    let dir = std::env::temp_dir().join(format!("flyco-install-arm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");

    let harness_path = dir.join("harness-good.sh");
    std::fs::write(&harness_path, arm_browser_harness(&install_fn, true)).expect("harness script");

    // x86_64 never downloads the ARM64 browser.
    let scratch = dir.join("x64");
    std::fs::create_dir_all(&scratch).expect("x64 scratch");
    let status = Command::new("/bin/sh")
        .arg(&harness_path)
        .arg(&scratch)
        .arg("flycod-linux-x86_64")
        .status()
        .expect("the x64 harness runs");
    assert!(status.success());
    let log = std::fs::read_to_string(scratch.join("log")).unwrap_or_default();
    assert!(
        log.is_empty(),
        "x64 downloads no ARM browser:
{log}"
    );

    // aarch64: the pinned URL, the checksum before extraction.
    let scratch = dir.join("arm64");
    std::fs::create_dir_all(&scratch).expect("arm64 scratch");
    let status = Command::new("/bin/sh")
        .arg(&harness_path)
        .arg(&scratch)
        .arg("flycod-linux-aarch64")
        .status()
        .expect("the arm64 harness runs");
    assert!(status.success(), "arm64 harness ran cleanly");
    let log = std::fs::read_to_string(scratch.join("log")).expect("the stub log");
    let version = assignment(&asset(INSTALLER.name), "chrome_arm_version");
    let sha = assignment(&asset(INSTALLER.name), "chrome_arm_sha256");
    assert!(
        log.contains(&format!(
            "DOWNLOAD https://storage.googleapis.com/chrome-for-testing-public/{version}/linux-arm64/chrome-linux-arm64.zip"
        )),
        "the pinned Chrome for Testing ARM64 zip:
{log}"
    );
    // The digest line the script pipes in — sha and the real zip path.
    assert!(
        log.contains(&format!(
            "SHA256SUM --check - :: {sha}  {}/chrome-arm.zip",
            scratch.display()
        )),
        "sha256sum checked the pinned digest against the zip:
{log}"
    );
    let download = log.find("DOWNLOAD").expect("downloaded");
    let checked = log.find("SHA256SUM").expect("verified");
    let unzipped = log.find("UNZIP").expect("extracted");
    assert!(
        download < checked && checked < unzipped,
        "checksum before extraction:
{log}"
    );
    assert!(
        log.contains("/opt/flyco/may-browser"),
        "installed under the image's browser root:
{log}"
    );

    // A bad digest fails before unzip.
    let bad_harness = dir.join("harness-bad.sh");
    std::fs::write(&bad_harness, arm_browser_harness(&install_fn, false)).expect("bad harness");
    let scratch = dir.join("bad");
    std::fs::create_dir_all(&scratch).expect("bad scratch");
    let status = Command::new("/bin/sh")
        .arg(&bad_harness)
        .arg(&scratch)
        .arg("flycod-linux-aarch64")
        .status()
        .expect("the bad harness runs");
    assert!(!status.success(), "a bad digest stops the install");
    let log = std::fs::read_to_string(scratch.join("log")).unwrap_or_default();
    assert!(
        !log.contains("UNZIP"),
        "nothing extracts after a bad digest:
{log}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
