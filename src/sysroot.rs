use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::cargo_cmd::{CargoCmd, cargo_cmd, get_env_value, rustup_auto_install_enabled};
use crate::cli::Args;

const CARGO_TOML: &str = include_str!("dummy/_Cargo.toml");
const LIB_RS: &str = include_str!("dummy/_lib.rs");

/// Flag that gates loading a custom target specification. Custom targets
/// became unstable in Rust 1.95, so newer toolchains only accept them on the
/// nightly channel and only when this flag is passed.
pub(crate) const UNSTABLE_TARGET_SPEC_FLAG: &str = "-Zunstable-options";

fn rust_src_install_command(args: &Args) -> Option<std::process::Command> {
    let toolchain = get_env_value(&args.env, "RUSTUP_TOOLCHAIN")?;
    if !rustup_auto_install_enabled(get_env_value(&args.env, "RUSTUP_AUTO_INSTALL")) {
        return None;
    }
    let mut command = std::process::Command::new("rustup");
    command
        .env_clear()
        .envs(&args.env)
        .args(["--quiet", "component", "add", "rust-src", "--toolchain"])
        .arg(toolchain);
    Some(command)
}

/// Queries the version of the cargo release in use.
fn cargo_version(args: &Args) -> Result<semver::Version> {
    let output = cargo_cmd(&args.env)?
        .current_dir(&args.current_dir)
        .arg("version")
        .arg("--verbose")
        .checked_output()
        .context("Failed to get cargo version")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let release = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("release: "))
        .map(str::trim)
        .context("Failed to parse cargo version")?;

    semver::Version::parse(release)
        .with_context(|| format!("Failed to parse cargo version {release:?}"))
}

/// Asks rustc to print the configuration of the hyperlight target, which forces
/// it to load the custom target specification from the sysroot.
fn probe_target_spec(args: &Args, extra_flags: &[&str]) -> Result<Output> {
    let rustc = match get_env_value(&args.env, "RUSTC")
        .or_else(|| get_env_value(&args.env, "CARGO_BUILD_RUSTC"))
    {
        Some(rustc) => PathBuf::from(rustc),
        None => which::which("rustc").context("Failed to find rustc")?,
    };

    std::process::Command::new(rustc)
        .env_clear()
        .envs(args.env.iter())
        .current_dir(&args.current_dir)
        .arg("--sysroot")
        .arg(args.sysroot_dir())
        .arg("--target")
        .arg::<&str>(args.target.as_ref())
        .args(extra_flags)
        .arg("--print=cfg")
        .stdin(Stdio::null())
        .output()
        .context("Failed to run rustc")
}

/// Checks that the toolchain in use can load the custom target specification
/// describing the hyperlight guest target, and records whether doing so
/// requires [`UNSTABLE_TARGET_SPEC_FLAG`].
///
/// The target specification must already have been written to the sysroot.
fn check_target_spec_support(args: &mut Args) -> Result<()> {
    let output = probe_target_spec(args, &[])?;
    if output.status.success() {
        args.unstable_target_spec = false;
        return Ok(());
    }

    if probe_target_spec(args, &[UNSTABLE_TARGET_SPEC_FLAG])?
        .status
        .success()
    {
        args.unstable_target_spec = true;
        return Ok(());
    }

    let target = &args.target;
    let stderr = String::from_utf8_lossy(&output.stderr);
    bail!(
        "This toolchain cannot build for {target}.

The hyperlight guest targets are described by a custom target specification, \
which rustc rejected:

{}

Custom target specifications were made unstable in Rust 1.95, so they are only \
available on earlier releases or on nightly. For example, pin the toolchain for \
your project by adding a `rust-toolchain.toml` file next to your `Cargo.toml`:

    [toolchain]
    channel = \"1.94.0\"

or select the toolchain for a single invocation with rustup:

    cargo +1.94.0 hyperlight build
    cargo +nightly hyperlight build",
        stderr.trim_end()
    );
}

#[derive(serde::Deserialize, Default, Debug)]
pub(crate) struct CargoBuildMessageTarget {
    pub(crate) name: String,
}

#[derive(serde::Deserialize, Debug)]
pub(crate) struct CargoBuildMessage {
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) target: CargoBuildMessageTarget,
    #[serde(default)]
    pub(crate) filenames: Vec<PathBuf>,
}

pub fn build(args: &mut Args) -> Result<()> {
    let cargo_version = cargo_version(args)?;

    let sysroot_dir = args.sysroot_dir();
    let target_dir = args.build_dir();
    let triplet_dir = args.triplet_dir();
    let crate_dir = args.crate_dir();
    let lib_dir = args.rust_libs_dir();

    std::fs::create_dir_all(&triplet_dir).context("Failed to create sysroot directories")?;
    let target_spec = args.target.write_spec(args, &triplet_dir)?;

    check_target_spec_support(args)?;

    let cargo_toml = CARGO_TOML.replace("0.0.0", &cargo_version.to_string());

    std::fs::create_dir_all(&crate_dir).context("Failed to create target directory")?;
    std::fs::write(crate_dir.join("Cargo.toml"), cargo_toml)
        .context("Failed to write Cargo.toml")?;
    std::fs::write(crate_dir.join("lib.rs"), LIB_RS).context("Failed to write lib.rs")?;

    // Install rust-src only when rustup provisioning is enabled.
    if let Some(mut command) = rust_src_install_command(args) {
        command
            .checked_output()
            .context("Failed to get Rust's std lib sources")?;
    }

    // Build the sysroot
    let output = cargo_cmd(&args.env)?
        .current_dir(&args.current_dir)
        .arg("build")
        .target(&args.target)
        .manifest_path(&Some(crate_dir.join("Cargo.toml")))
        .target_dir(&target_dir)
        .arg("-Zbuild-std=core,alloc")
        .arg("-Zbuild-std-features=compiler_builtins/mem")
        .arg("--release")
        .arg("--message-format=json")
        // The core, alloc and compiler_builtins crates use unstable features
        .allow_unstable()
        .append_rustflags(if args.unstable_target_spec {
            UNSTABLE_TARGET_SPEC_FLAG
        } else {
            ""
        })
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .sysroot(&sysroot_dir)
        .output()
        .context("Failed to build sysroot cargo project")?;

    ensure!(
        output.status.success(),
        "Failed to build sysroot\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let messages = String::from_utf8_lossy(&output.stdout);
    let mut artifacts = Vec::new();

    for message in messages.lines() {
        let message = serde_json::from_str::<CargoBuildMessage>(message)
            .context("Failed to parse sysroot build message")?;
        if message.reason == "compiler-artifact" {
            let name = message.target.name;
            if name == "core" || name == "alloc" || name == "compiler_builtins" {
                artifacts.extend(message.filenames);
            }
        }
    }

    args.sysroot_fingerprint = Some(install_artifacts(&lib_dir, &mut artifacts, &target_spec)?);

    Ok(())
}

fn file_digest(path: &Path) -> Result<sha2::digest::Output<Sha256>> {
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("Failed to open sysroot artifact {}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = file
            .read(&mut buffer)
            .with_context(|| format!("Failed to read sysroot artifact {}", path.display()))?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(digest.finalize())
}

fn install_artifacts(
    lib_dir: &Path,
    artifacts: &mut [PathBuf],
    target_spec: &str,
) -> Result<String> {
    ensure!(!artifacts.is_empty(), "No sysroot artifacts were produced");
    std::fs::create_dir_all(lib_dir).context("Failed to create sysroot lib directory")?;

    for entry in lib_dir
        .read_dir()
        .context("Failed to read sysroot lib directory")?
    {
        let path = entry
            .context("Failed to read sysroot directory entry")?
            .path();
        if !artifacts
            .iter()
            .any(|file| file.file_name() == path.file_name())
        {
            std::fs::remove_file(path).context("Failed to remove old sysroot artifact")?;
        }
    }

    // Include names as well as contents, in a stable order independent of Cargo's messages.
    artifacts.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    let mut fingerprint = Sha256::new();
    fingerprint.update(target_spec.as_bytes());
    for artifact in artifacts {
        let filename = artifact
            .file_name()
            .context("Invalid sysroot artifact path")?;
        let digest = file_digest(artifact)?;
        fingerprint.update(filename.as_encoded_bytes());
        fingerprint.update([0]);
        fingerprint.update(digest);
        let dst = lib_dir.join(filename);
        if !dst
            .try_exists()
            .context("Failed to check sysroot artifact")?
            || file_digest(&dst)? != digest
        {
            std::fs::copy(artifact, dst).context("Failed to copy sysroot artifact")?;
        }
    }

    Ok(format!("{:x}", fingerprint.finalize()))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn sysroot_fingerprint_tracks_contents_names_and_target_spec() {
        let dir = tempfile::tempdir().unwrap();
        let core = dir.path().join("libcore.rlib");
        let alloc = dir.path().join("liballoc.rlib");
        let lib_dir = dir.path().join("installed");
        std::fs::write(&core, b"core v1").unwrap();
        std::fs::write(&alloc, b"alloc").unwrap();
        let mut artifacts = vec![core.clone(), alloc.clone()];
        let first = install_artifacts(&lib_dir, &mut artifacts, "target v1").unwrap();
        let modified = std::fs::metadata(lib_dir.join("libcore.rlib"))
            .unwrap()
            .modified()
            .unwrap();
        artifacts.reverse();
        assert_eq!(
            first,
            install_artifacts(&lib_dir, &mut artifacts, "target v1").unwrap()
        );
        assert_eq!(
            modified,
            std::fs::metadata(lib_dir.join("libcore.rlib"))
                .unwrap()
                .modified()
                .unwrap()
        );

        std::fs::write(&core, b"core v2").unwrap();
        let changed = install_artifacts(&lib_dir, &mut artifacts, "target v1").unwrap();
        assert_ne!(first, changed);
        assert_eq!(
            std::fs::read(lib_dir.join("libcore.rlib")).unwrap(),
            b"core v2"
        );
        assert_ne!(
            changed,
            install_artifacts(&lib_dir, &mut artifacts, "target v2").unwrap()
        );

        let renamed = dir.path().join("libcore-new.rlib");
        std::fs::rename(core, &renamed).unwrap();
        artifacts = vec![renamed, alloc];
        assert_ne!(
            changed,
            install_artifacts(&lib_dir, &mut artifacts, "target v1").unwrap()
        );
        assert!(!lib_dir.join("libcore.rlib").exists());
    }

    #[ignore]
    #[test]
    fn guest_dependency_cache_follows_sysroot_contents() {
        use crate::CargoCommandExt;

        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("Cargo.toml");
        std::fs::create_dir(dir.path().join("dependency")).unwrap();
        std::fs::write(
            &manifest,
            "[package]\nname = 'guest'\nversion = '0.1.0'\nedition = '2024'\n\
             [lib]\npath = 'lib.rs'\n\
             [dependencies]\ndependency = { path = 'dependency' }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "#![no_std]\npub use dependency::value;\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("dependency/Cargo.toml"),
            "[package]\nname = 'dependency'\nversion = '0.1.0'\nedition = '2024'\n\
             [lib]\npath = 'lib.rs'\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("dependency/lib.rs"),
            "#![no_std]\npub fn value() -> u32 { core::hint::black_box(42) }\n",
        )
        .unwrap();

        let toolchain = dir.path().join("rust-toolchain.toml");
        std::fs::write(
            &toolchain,
            "[toolchain]\nchannel = '1.94.1'\ncomponents = ['rust-src']\n",
        )
        .unwrap();
        let mut command = crate::cargo().unwrap();
        command
            .toolchain_file(&toolchain)
            .unwrap()
            .current_dir(dir.path())
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .args(["build", "--manifest-path"])
            .arg(&manifest)
            .arg("--target-dir")
            .arg(dir.path().join("target"));
        let mut args = command.build_args();
        build(&mut args).unwrap();

        let dependency_is_fresh = |args: &Args| {
            let output = cargo_cmd(&args.env)
                .unwrap()
                .current_dir(dir.path())
                .args(["build", "--message-format=json"])
                .manifest_path(&Some(manifest.clone()))
                .populate_from_args(args, false)
                .checked_output()
                .unwrap();
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|message| {
                    message["reason"] == "compiler-artifact"
                        && message["target"]["name"] == "dependency"
                })
                .unwrap()["fresh"]
                .as_bool()
                .unwrap()
        };
        assert!(!dependency_is_fresh(&args));
        let first = args.sysroot_fingerprint.clone();
        build(&mut args).unwrap();
        assert_eq!(first, args.sysroot_fingerprint);
        assert!(dependency_is_fresh(&args));

        // Change only the sysroot build; keep the guest's environment and paths unchanged.
        args.env
            .insert("RUSTFLAGS".into(), "-Cdebug-assertions=yes".into());
        build(&mut args).unwrap();
        args.env.remove(std::ffi::OsStr::new("RUSTFLAGS"));
        assert_ne!(first, args.sysroot_fingerprint);
        assert!(!dependency_is_fresh(&args));
        assert!(dependency_is_fresh(&args));
    }

    #[cfg(unix)]
    #[test]
    fn target_spec_probe_honors_cargo_build_rustc() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let configured_rustc = dir.path().join("configured-rustc");
        let explicit_rustc = dir.path().join("explicit-rustc");
        for (path, code) in [(&configured_rustc, 42), (&explicit_rustc, 43)] {
            std::fs::write(path, format!("#!/bin/sh\nexit {code}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut args = crate::cargo().unwrap().build_args();
        args.env.remove(std::ffi::OsStr::new("RUSTC"));
        args.env.insert(
            "CARGO_BUILD_RUSTC".into(),
            configured_rustc.into_os_string(),
        );
        assert_eq!(
            probe_target_spec(&args, &[]).unwrap().status.code(),
            Some(42)
        );

        args.env
            .insert("RUSTC".into(), explicit_rustc.into_os_string());
        assert_eq!(
            probe_target_spec(&args, &[]).unwrap().status.code(),
            Some(43)
        );
    }

    #[cfg(unix)]
    #[test]
    fn rust_src_install_failure_does_not_print_inherited_credentials() {
        use std::os::unix::fs::PermissionsExt;

        const KEY: &str = "CARGO_REGISTRIES_HYPERLIGHT_TEST_TOKEN";
        const VALUE: &str = "dummy-inherited-credential-for-install-failure";
        if std::env::var_os(KEY).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sysroot::tests::rust_src_install_failure_does_not_print_inherited_credentials",
                ])
                .env(KEY, VALUE)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let rustup = dir.path().join("rustup");
        std::fs::write(
            &rustup,
            "#!/bin/sh\necho 'dummy rust-src install failure' >&2\nexit 42\n",
        )
        .unwrap();
        std::fs::set_permissions(&rustup, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = crate::cargo().unwrap();
        command
            .env("PATH", dir.path())
            .env("RUSTUP_TOOLCHAIN", "guest-toolchain")
            .env("RUSTUP_AUTO_INSTALL", "1");
        let args = command.build_args();
        assert_eq!(
            get_env_value(&args.env, KEY),
            Some(std::ffi::OsStr::new(VALUE))
        );
        let error = rust_src_install_command(&args)
            .unwrap()
            .checked_output()
            .err()
            .unwrap();
        let diagnostic = format!("{error:#}");
        for expected in [
            "rustup",
            "rust-src",
            "guest-toolchain",
            "code 42",
            "dummy rust-src install failure",
        ] {
            assert!(diagnostic.contains(expected), "{diagnostic}");
        }
        assert!(!diagnostic.contains(KEY), "{diagnostic}");
        assert!(!diagnostic.contains(VALUE), "{diagnostic}");
    }

    #[cfg(windows)]
    #[test]
    fn rust_src_toolchain_lookup_is_case_insensitive() {
        let mut command = crate::cargo().unwrap();
        command
            .env("rustup_toolchain", "guest-toolchain")
            .env("rustup_auto_install", "1");
        let install = rust_src_install_command(&command.build_args()).unwrap();
        assert_eq!(
            install.get_args().last(),
            Some(std::ffi::OsStr::new("guest-toolchain"))
        );
    }

    #[test]
    fn rust_src_provisioning_uses_guest_environment() {
        let mut command = crate::cargo().unwrap();
        command
            .env_clear()
            .env("RUSTUP_TOOLCHAIN", "guest-toolchain")
            .env("RUSTUP_AUTO_INSTALL", "0");
        assert!(rust_src_install_command(&command.build_args()).is_none());

        for value in [Some("1"), None] {
            if let Some(value) = value {
                command.env("RUSTUP_AUTO_INSTALL", value);
            } else {
                command.env_remove("RUSTUP_AUTO_INSTALL");
            }
            let install = rust_src_install_command(&command.build_args()).unwrap();
            assert_eq!(install.get_program(), "rustup");
            assert_eq!(
                install.get_args().collect::<Vec<_>>(),
                [
                    "--quiet",
                    "component",
                    "add",
                    "rust-src",
                    "--toolchain",
                    "guest-toolchain"
                ]
            );
        }

        command.env_remove("RUSTUP_TOOLCHAIN");
        assert!(rust_src_install_command(&command.build_args()).is_none());
    }
}
