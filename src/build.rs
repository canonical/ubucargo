//! Builds a Debian source tree and optionally tests its binary packages.

use std::{env, fs, path::PathBuf, process::Command};

use anyhow::{Context, Result, bail};

use crate::{
    apt,
    changelog::read_top_changelog,
    input::{Distribution, Suite, parse_suite, split_archive_suite},
    resolve::find_parent_package,
    util::run_command,
};

/// Build a source package with sbuild.
#[derive(clap::Args)]
pub struct BuildArgs {
    /// Source package directory. Defaults to the nearest enclosing package.
    #[arg(value_name = "PACKAGE-DIR")]
    package_dir: Option<PathBuf>,

    /// Target suite (ubuntu:SUITE, debian:SUITE, or an Ubuntu series). Defaults to Ubuntu development.
    #[arg(long, value_name = "SUITE", value_parser = parse_suite)]
    suite: Option<Suite>,

    /// Run autopkgtest on the newly built binaries.
    #[arg(long)]
    test: bool,

    /// Supply local dependency debs for the build and tests. Paths are relative to the working directory.
    #[arg(long, value_name = "DEB", num_args = 1..)]
    extra_packages: Vec<PathBuf>,
}

/// Builds both architecture-dependent and independent binaries beside the source tree.
pub fn run(args: BuildArgs) -> Result<()> {
    let root = match args.package_dir {
        Some(path) => path
            .canonicalize()
            .with_context(|| format!("resolve {}", path.display()))?,
        None => find_parent_package(&env::current_dir()?)
            .context("not inside a source package; supply PACKAGE-DIR")?,
    };
    let parent = root
        .parent()
        .context("source package has no parent directory")?;
    let top = read_top_changelog(&root.join("debian/changelog"))?;
    let suite = match args.suite {
        Some(suite) => suite,
        None => Suite {
            distribution: Distribution::Ubuntu,
            name: apt::read_development_series()?,
        },
    };
    let vendor = match suite.distribution {
        Distribution::Ubuntu => "Ubuntu",
        Distribution::Debian => "Debian",
    };
    let arch = apt::read_architecture()?;
    let mut build = Command::new("sbuild");
    build
        .current_dir(parent)
        .args([
            "--chroot-mode=unshare",
            "--no-run-autopkgtest",
            "--no-source",
            "--no-clean-source",
            "--arch-any",
            "--arch-all",
        ])
        .arg("--arch")
        .arg(&arch)
        .arg("--dist")
        .arg(&suite.name)
        .arg("--build-dir")
        .arg(parent)
        .arg(format!(
            "--starting-build-commands=dpkg-vendor --is {vendor}"
        ));

    let repo = if args.test && !args.extra_packages.is_empty() {
        Some(tempfile::tempdir().context("create extra package repository")?)
    } else {
        None
    };
    for (index, path) in args.extra_packages.iter().enumerate() {
        let mut deb = std::path::absolute(path)?;
        if !deb.is_file() || deb.extension().is_none_or(|ext| ext != "deb") {
            bail!("expected a .deb file: {}", deb.display());
        }
        if let Some(repo) = &repo {
            // Both stages use the selected file even if the build replaces it in the output directory.
            let staged = repo.path().join(format!("{index}.deb"));
            fs::copy(&deb, &staged).with_context(|| format!("stage {}", deb.display()))?;
            deb = staged;
        }
        build.arg("--extra-package").arg(deb);
    }
    let version = top
        .version
        .split_once(':')
        .map_or(top.version.as_str(), |(_, version)| version);
    let package = format!("{}_{version}", top.source);
    let changes = parent.join(format!("{package}_{arch}.changes"));
    let previous = if args.test && changes.try_exists()? {
        Some(fs::metadata(&changes)?.modified()?)
    } else {
        None
    };
    let status = build.arg(&root).status().context("run sbuild")?;
    if !status.success() {
        bail!("sbuild failed ({status})");
    }
    if !args.test {
        return Ok(());
    }

    // A customized sbuild filename must not make us test an earlier build.
    let built = fs::metadata(&changes)
        .with_context(|| format!("expected sbuild output {}", changes.display()))?;
    if Some(built.modified()?) == previous {
        bail!("sbuild did not update {}", changes.display());
    }
    let mut test = Command::new("autopkgtest");
    test.current_dir(parent)
        .arg("--apt-upgrade")
        .arg(format!("{package}.dsc"))
        .arg(&changes);

    if let Some(repo) = &repo {
        let index = run_command(
            Command::new("apt-ftparchive")
                .current_dir(repo.path())
                .args(["packages", "."]),
            "index extra packages",
        )?;
        fs::write(repo.path().join("Packages"), index.stdout)?;
        test.arg(format!(
            "--copy={}:/tmp/ubucargo-deps",
            repo.path().display()
        ))
        .arg("--add-apt-source=deb [trusted=yes] file:///tmp/ubucargo-deps ./");
    }

    // Bootstrap pocket testbeds from the base release and enable the requested pocket in APT.
    let (mut release, pocket) = split_archive_suite(&suite.name);
    if let Some(pocket) = pocket {
        test.arg(format!("--apt-pocket={pocket}"));
    } else if suite.distribution == Distribution::Debian
        && matches!(release, "experimental" | "rc-buggy")
    {
        release = "unstable";
        test.arg("--add-apt-release=experimental");
    }
    let status = test
        .args(["--", "unshare", "--release", release, "--arch", &arch])
        .status()
        .context("run autopkgtest")?;
    match status.code() {
        Some(0) => (),
        Some(2) => eprintln!("autopkgtest: skipped tests or flaky failures"),
        Some(8) => eprintln!("autopkgtest: no tests ran or all non-superficial tests were skipped"),
        _ => bail!("autopkgtest failed ({status})"),
    }
    Ok(())
}
