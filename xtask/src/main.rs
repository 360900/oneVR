//! Builds, installs and packages oneVR from its components.
//!
//! Each component keeps its own build system: xrizer and wayvr are separate
//! cargo workspaces, WiVRn is CMake.

use std::env;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};

mod rebrand;

const USAGE: &str = "usage: cargo xtask <command>

commands:
  build [--release] [--prefix P] [--i686] [--only C,...]
        build the components (xrizer, wivrn, wayvr, onevr) for prefix P
        (default /opt/onevr); --i686 also builds the 32-bit xrizer; --only
        rebuilds some of them and needs the same options as the last full build
  install [--destdir D]
        install the last build into its prefix, under D if given
  dist [--prefix P]
        release build with --i686, packed into target/dist/onevr-<version>-x86_64.tar.gz
  apk [--debug | --store] [-- CMAKE_ARGS...]
        build the headset APK into target/dist (needs the Android SDK and NDK);
        --store builds the Meta Horizon Store's app and signs it with the key
        store in ONEVR_STORE_KEYSTORE (alias ONEVR_STORE_KEY_ALIAS, default
        onevr), asking for its password
  store-check
        tell whether the headset protocol changed since the last store-* tag,
        the commit of the build the store has
  run [BUILD_ARGS...] [-- ONEVR_ARGS...]
        build into target/stage, install there and start its onevr, for testing
        from the tree; BUILD_ARGS as for build, without --prefix
  frame
        build the headset app for the Steam Frame into target/dist (needs an
        arm64 host, such as Valve's steamrt4 arm64 SDK container)
  client
        build WiVRn's desktop headset client into target/client-stage, for testing
        the server without a headset
  rebrand [--check | --accept-images]
        show oneVR instead of WiVRn and WayVR to users; run after merging an
        upstream; --accept-images records upstream images oneVR replaces once
        their replacements were reviewed
  version
        print the oneVR version";

const COMPONENTS: [&str; 4] = ["xrizer", "wivrn", "wayvr", "onevr"];
/// xrizer's helpers, started from each vrclient.so's directory: the crash dialog, and the desktop
/// keyboard for games' text entries without WayVR's keyboard
const XRIZER_HELPERS: [&str; 2] = ["xrizer-crash-dialog", "xrizer-keyboard"];
const DEFAULT_PREFIX: &str = "/opt/onevr";
const I686: &str = "i686-unknown-linux-gnu";

/// Set by `cargo run` for xtask itself. RUSTUP_TOOLCHAIN would also override
/// any rust-toolchain.toml inside the components.
const CARGO_RUN_ENV: [&str; 6] = [
    "RUSTUP_TOOLCHAIN",
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_CRATE_NAME",
    "CARGO_BIN_NAME",
    "CARGO_PRIMARY_PACKAGE",
];

type Result<T = ()> = std::result::Result<T, String>;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or_default();
    let res = match args.first().map(String::as_str) {
        Some("build") => build(rest),
        Some("install") => install(rest),
        Some("dist") => dist(rest),
        Some("apk") => apk(rest),
        Some("store-check") => store_check(),
        Some("frame") => frame(rest),
        Some("client") => client(rest),
        Some("run") => run_staged(rest),
        Some("rebrand") => rebrand::run(rest),
        Some("version") => version().map(|v| println!("{v}")),
        _ => Err(USAGE.into()),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

fn target() -> PathBuf {
    root().join("target")
}

/// Settings of the last `build`, which `install` needs.
#[derive(PartialEq)]
struct Build {
    prefix: PathBuf,
    release: bool,
    i686: bool,
}

impl Build {
    fn path() -> PathBuf {
        target().join("onevr-build")
    }

    fn save(&self) -> Result {
        fs::create_dir_all(target()).map_err(|e| format!("creating target: {e}"))?;
        let text = format!(
            "prefix={}\nrelease={}\ni686={}\n",
            self.prefix.display(),
            self.release,
            self.i686
        );
        fs::write(Self::path(), text).map_err(|e| format!("writing build settings: {e}"))
    }

    fn load() -> Result<Self> {
        let text = fs::read_to_string(Self::path())
            .map_err(|_| "no build found, run `cargo xtask build` first".to_string())?;
        let get = |key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                .ok_or_else(|| format!("{}: missing {key}", Self::path().display()))
        };
        Ok(Self {
            prefix: get("prefix")?.into(),
            release: get("release")? == "true",
            i686: get("i686")? == "true",
        })
    }

    fn profile(&self) -> &'static str {
        if self.release { "release" } else { "debug" }
    }

    /// WiVRn's CMake dir. Each build type needs its own, or every switch
    /// between dev and release builds recompiles all of WiVRn and Monado.
    fn wivrn_dir(&self) -> PathBuf {
        target().join(if self.release { "wivrn" } else { "wivrn-dev" })
    }
}

fn build(args: &[String]) -> Result {
    let mut b = Build {
        prefix: DEFAULT_PREFIX.into(),
        release: false,
        i686: false,
    };
    let mut only = COMPONENTS.to_vec();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--release" => b.release = true,
            "--i686" => b.i686 = true,
            "--prefix" => b.prefix = value(&mut it, arg)?.into(),
            "--only" => {
                only = value(&mut it, arg)?.split(',').collect();
                if let Some(c) = only.iter().find(|c| !COMPONENTS.contains(c)) {
                    return Err(format!("unknown component {c}"));
                }
            }
            _ => return Err(format!("build: unknown argument {arg}\n\n{USAGE}")),
        }
    }
    if !b.prefix.is_absolute() {
        return Err("--prefix must be an absolute path".into());
    }
    // A desktop entry's program path can't contain '=', and a newline would
    // also break target/onevr-build.
    let prefix = b.prefix.to_string_lossy();
    if prefix.contains(|c: char| c == '=' || c.is_control()) {
        return Err("--prefix can't contain '=' or control characters".into());
    }
    // CMake caches the prefix with '..' collapsed, which install() would never
    // match with the record (and tar strips it from dist's member names).
    if b.prefix.components().any(|c| c == Component::ParentDir) {
        return Err("--prefix can't contain '..'".into());
    }
    // install() takes every component built with the recorded options, so
    // building only some with other options would mix builds.
    if COMPONENTS.iter().any(|c| !only.contains(c)) {
        let last = Build::load()
            .map_err(|_| "--only needs an earlier full build; build all components first")?;
        if last != b {
            let flags = match (last.release, last.i686) {
                (true, true) => "--release --i686",
                (true, false) => "--release",
                (false, true) => "--i686",
                (false, false) => "no --release or --i686",
            };
            return Err(format!(
                "--only needs the last full build's options ({flags}, prefix {}); build all components to change them",
                last.prefix.display()
            ));
        }
    }

    let ver = version()?;
    for c in COMPONENTS.iter().filter(|c| only.contains(c)) {
        eprintln!("xtask: building {c}");
        match *c {
            "xrizer" => build_xrizer(&b, &ver)?,
            "wivrn" => build_wivrn(&b, &ver)?,
            "wayvr" => build_wayvr(&b)?,
            "onevr" => build_onevr(&b, &ver)?,
            _ => unreachable!(),
        }
    }
    // Saved last, so a failed build doesn't record options its artifacts lack.
    b.save()
}

fn build_xrizer(b: &Build, ver: &str) -> Result {
    // A version that changes every commit would rebuild all of xrizer, so dev
    // builds use a fixed one.
    let xrizer_version = if b.release {
        format!("onevr-{ver}")
    } else {
        "onevr-dev".into()
    };
    let targets = if b.i686 {
        vec![None, Some(I686)]
    } else {
        vec![None]
    };
    for t in targets {
        let mut cmd = cargo(&root().join("xrizer"));
        cmd.args(["xbuild", "--locked", "--features", "static-openxr"])
            .env("CARGO_TARGET_DIR", target().join("xrizer"))
            .env("XRIZER_VERSION", &xrizer_version);
        if b.release {
            cmd.arg("--release");
        }
        if let Some(t) = t {
            cmd.args(["--target", t]);
            // cc looks for i686-linux-gnu-gcc or x86_64-linux-gnu-gcc, which
            // Fedora has neither of; the host compiler builds 32-bit with -m32.
            let var = t.replace('-', "_");
            for (cc, tool) in [("CC", "gcc"), ("CXX", "g++")] {
                let key = format!("{cc}_{var}");
                if env::var_os(&key).is_none() {
                    cmd.env(key, tool);
                }
            }
        }
        run(cmd)?;
    }
    Ok(())
}

fn build_wivrn(b: &Build, ver: &str) -> Result {
    let dir = b.wivrn_dir();
    // Put oneVR's xrizer ahead of the places WiVRn searches by default.
    let compat = format!(
        "{}:{}",
        b.prefix.join("lib/xrizer").display(),
        wivrn_compat_search_path()?
    );
    let mut cmd = Command::new("cmake");
    cmd.arg("-S")
        .arg(root().join("wivrn"))
        .arg("-B")
        .arg(&dir)
        .args(["-G", "Ninja"])
        .arg(format!(
            "-DCMAKE_BUILD_TYPE={}",
            if b.release {
                "Release"
            } else {
                "RelWithDebInfo"
            }
        ))
        .arg(format!("-DCMAKE_INSTALL_PREFIX={}", b.prefix.display()))
        .args([
            "-DCMAKE_INSTALL_LIBDIR=lib",
            "-DWIVRN_BUILD_SERVER=ON",
            "-DWIVRN_BUILD_DASHBOARD=OFF",
            "-DWIVRN_BUILD_CLIENT=OFF",
            "-DWIVRN_BUILD_WIVRNCTL=ON",
            "-DWIVRN_BUILD_TEST=ON",
        ])
        // WiVRn would describe the oneVR checkout anyway; passing it keeps the
        // server and APK on the same string.
        .arg(format!("-DGIT_DESC={ver}"))
        .arg(format!("-DGIT_COMMIT={}", git(&["rev-parse", "HEAD"])?))
        .arg(format!("-DOVR_COMPAT_SEARCH_PATH={compat}"))
        .arg(format!(
            "-DWIVRN_USE_X264={}",
            if have_x264() { "ON" } else { "OFF" }
        ));
    run(cmd)?;
    let mut cmd = Command::new("cmake");
    cmd.arg("--build").arg(&dir);
    run(cmd)
}

/// Fedora ships x264 only in RPM Fusion, so without
/// it the server is built with the hardware encoders alone. Set every build,
/// as CMake would otherwise keep an OFF from before x264 was installed.
fn have_x264() -> bool {
    let found = Command::new("pkg-config")
        .args(["--exists", "x264"])
        .status()
        .is_ok_and(|s| s.success());
    if !found {
        eprintln!("xtask: x264 not found, building the server without the x264 encoder");
    }
    found
}

/// The upstream default of OVR_COMPAT_SEARCH_PATH, read from WiVRn's CMakeLists.txt.
fn wivrn_compat_search_path() -> Result<String> {
    let path = root().join("wivrn/CMakeLists.txt");
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    text.split_once("set(OVR_COMPAT_SEARCH_PATH \"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(value, _)| value.to_string())
        .ok_or_else(|| format!("{}: OVR_COMPAT_SEARCH_PATH not found", path.display()))
}

/// The prefix the WiVRn build in `dir` is configured for, read from its CMakeCache.txt.
fn wivrn_install_prefix(dir: &Path) -> Result<PathBuf> {
    let path = dir.join("CMakeCache.txt");
    let text = fs::read_to_string(&path)
        .map_err(|_| format!("{} has no WiVRn build; build wivrn first", dir.display()))?;
    text.lines()
        .find_map(|l| l.strip_prefix("CMAKE_INSTALL_PREFIX:")?.split_once('='))
        .map(|(_, value)| PathBuf::from(value))
        .ok_or_else(|| format!("{}: CMAKE_INSTALL_PREFIX not found", path.display()))
}

fn build_wayvr(b: &Build) -> Result {
    let mut cmd = cargo(&root().join("wayvr"));
    cmd.args([
        "build", "--locked", "-p", "wayvr", "-p", "wayvrctl", "-p", "onevr-ui",
    ])
    .env("CARGO_TARGET_DIR", target().join("wayvr"));
    if b.release {
        cmd.arg("--release");
    }
    run(cmd)
}

fn build_onevr(b: &Build, ver: &str) -> Result {
    let mut cmd = cargo(root());
    cmd.args(["build", "--locked", "-p", "onevr"])
        .env("CARGO_TARGET_DIR", target())
        .env("ONEVR_VERSION", ver);
    if b.release {
        cmd.arg("--release");
    }
    run(cmd)
}

fn install(args: &[String]) -> Result {
    let mut destdir: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--destdir" => destdir = Some(absolute(value(&mut it, arg)?)?),
            _ => return Err(format!("install: unknown argument {arg}\n\n{USAGE}")),
        }
    }
    let b = Build::load()?;
    let prefix = match &destdir {
        Some(d) => d.join(b.prefix.strip_prefix("/").unwrap()),
        None => b.prefix.clone(),
    };

    // cmake --install takes the prefix WiVRn was configured for, which is also
    // compiled into the server.
    let wivrn = b.wivrn_dir();
    let configured = wivrn_install_prefix(&wivrn)?;
    if configured != b.prefix {
        return Err(format!(
            "{} is configured for {}, not {}; build wivrn for that prefix first",
            wivrn.display(),
            configured.display(),
            b.prefix.display()
        ));
    }
    let mut cmd = Command::new("cmake");
    cmd.arg("--install").arg(&wivrn);
    if let Some(d) = &destdir {
        cmd.env("DESTDIR", d);
    }
    run(cmd)?;

    // Only bin/ is needed at runtime, laid out like an OpenVR runtime.
    let profile = b.profile();
    let xrizer = target().join("xrizer");
    let xrizer_dst = prefix.join("lib/xrizer/bin");
    let xrizer_bin = xrizer.join(profile).join("bin");
    copy(
        &xrizer_bin.join("linux64/vrclient.so"),
        &xrizer_dst.join("linux64/vrclient.so"),
        0o755,
    )?;
    for helper in XRIZER_HELPERS {
        copy(
            &xrizer_bin.join("linux64").join(helper),
            &xrizer_dst.join("linux64").join(helper),
            0o755,
        )?;
    }
    copy(
        &xrizer_bin.join("version.txt"),
        &xrizer_dst.join("version.txt"),
        0o644,
    )?;
    // A 32-bit xrizer left by an earlier --i686 build would get out of date.
    for file in std::iter::once("vrclient.so").chain(XRIZER_HELPERS) {
        let xrizer32 = xrizer_dst.join(file);
        if b.i686 {
            copy(
                &xrizer.join(I686).join(profile).join("bin").join(file),
                &xrizer32,
                0o755,
            )?;
        } else if remove_file(&xrizer32)? {
            eprintln!(
                "xtask: removed {}, this build has no --i686",
                xrizer32.display()
            );
        }
    }

    for bin in ["wayvr", "wayvrctl", "onevr-ui"] {
        copy(
            &target().join("wayvr").join(profile).join(bin),
            &prefix.join("bin").join(bin),
            0o755,
        )?;
    }
    copy(
        &target().join(profile).join("onevr"),
        &prefix.join("bin/onevr"),
        0o755,
    )?;

    // WiVRn's dashboard installed the icon; oneVR doesn't build it.
    copy(
        &root().join("packaging/logo/onevr.svg"),
        &prefix.join("share/icons/hicolor/scalable/apps/io.github.onevr.svg"),
        0o644,
    )?;
    let applications = prefix.join("share/applications");
    let exec = |bin: &str| desktop_exec_arg(&b.prefix.join(bin).display().to_string());
    for (template, entry) in [
        // named after the window's app id, so desktops match the two
        ("onevr.desktop.in", "io.github.onevr.desktop"),
        // not in menus; KWin before 6.8 offers its screencast only to
        // clients whose entry lists it
        ("onevr-wayvr.desktop.in", "io.github.onevr.wayvr.desktop"),
    ] {
        let template = root().join("packaging").join(template);
        let desktop = fs::read_to_string(&template)
            .map_err(|e| format!("{}: {e}", template.display()))?
            .replace("@ONEVR@", &exec("bin/onevr"))
            .replace("@WAYVR@", &exec("bin/wayvr"))
            .replace("@PREFIX@", &desktop_string(&b.prefix.display().to_string()));
        write(&applications.join(entry), &desktop)?;
    }
    // io.github.onevr.desktop's old name
    remove_file(&applications.join("onevr.desktop"))?;

    eprintln!("xtask: installed to {}", prefix.display());
    Ok(())
}

fn dist(args: &[String]) -> Result {
    let mut prefix = DEFAULT_PREFIX.to_string();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--prefix" => prefix = value(&mut it, arg)?.into(),
            _ => return Err(format!("dist: unknown argument {arg}\n\n{USAGE}")),
        }
    }
    // Only the prefix is packed (see below); fail before the long build.
    if Path::new(&prefix).file_name().is_none() {
        return Err("dist: --prefix must be below /".into());
    }
    build(&strings(&["--release", "--i686", "--prefix", &prefix]))?;

    let dist = target().join("dist");
    let stage = dist.join("root");
    remove_dir(&stage)?;
    install(&strings(&["--destdir", &stage.display().to_string()]))?;

    let tarball = dist.join(format!("onevr-{}-x86_64.tar.gz", version()?));
    // Extracted into / as root, tar sets the owner and mode of every directory
    // in the archive, existing ones too. So pack only the prefix, not / or
    // /opt.
    pack(
        &stage,
        Path::new(&prefix).strip_prefix("/").unwrap(),
        &tarball,
    )?;
    remove_dir(&stage)?;
    if let Some(tag) = store_tag()?
        && !protocol_changes(&tag)?.is_empty()
    {
        eprintln!(
            "xtask: the protocol may differ from {tag}'s, the store's app: see cargo xtask store-check before releasing"
        );
    }
    println!("{}", tarball.display());
    Ok(())
}

/// Packs `member` of `stage` into `tarball`, owned by root and with modes that
/// don't depend on the builder.
fn pack(stage: &Path, member: &Path, tarball: &Path) -> Result {
    let mut cmd = Command::new("tar");
    cmd.args([
        "--owner=0",
        "--group=0",
        "--numeric-owner",
        "--mode=u=rwX,go=rX,a-s",
        "--sort=name",
    ])
    .arg("-C")
    .arg(stage)
    .arg("-czf")
    .arg(tarball)
    .arg(member);
    run(cmd)
}

fn apk(args: &[String]) -> Result {
    let mut debug = false;
    let mut store = false;
    let mut cmake_args: &[String] = &[];
    for (i, arg) in args.iter().enumerate() {
        match arg.as_str() {
            "--debug" => debug = true,
            "--store" => store = true,
            "--" => {
                cmake_args = &args[i + 1..];
                break;
            }
            _ => return Err(format!("apk: unknown argument {arg}\n\n{USAGE}")),
        }
    }

    if debug && store {
        return Err("apk: --debug and --store exclude each other".into());
    }
    // Checked before the long build
    let key = if store {
        store_key()?
    } else if debug {
        None
    } else {
        release_key()
    };
    let sdk = android_sdk()?;

    let ver = version()?;
    let wivrn = root().join("wivrn");
    // The store's app and the APK from GitHub have different keys, so they are
    // different packages: one couldn't replace the other.
    let (id, name, preset) = if debug {
        ("com.weldiva.onevr.debug", "oneVR Debug", "android-Debug")
    } else if store {
        ("com.weldiva.onevr", "oneVR", "android-Oculus")
    } else {
        ("com.weldiva.onevr.free", "oneVR", "android-Release")
    };
    let on_off = |on| if on { "ON" } else { "OFF" };
    let dir = target().join(preset);
    let mut cmd = Command::new("cmake");
    cmd.current_dir(&wivrn)
        .args(["--preset", preset, "-B"])
        .arg(&dir)
        .arg(format!(
            "-DCMAKE_ANDROID_NDK={}",
            android_ndk(&sdk)?.display()
        ))
        .arg(format!("-DCPACK_APK_SDK_ROOT={}", sdk.display()))
        .arg(format!(
            "-DFETCHCONTENT_BASE_DIR={}",
            target().join("android-fetch").display()
        ))
        .arg(format!("-DWIVRN_APK_PACKAGE={id}"))
        .arg(format!("-DWIVRN_APK_NAME={name}"))
        .arg(format!(
            "-DWIVRN_APK_VERSION_CODE={}",
            git(&["rev-list", "--count", "HEAD"])?
        ))
        .arg("-DWIVRN_CSS=images/wivrn-release.css")
        .arg(format!("-DONEVR_STORE_BUILD={}", on_off(store)))
        // cpack only signs with the debug key, the others are kept off its command line
        .arg(format!("-DCPACK_APK_SIGN={}", on_off(debug)))
        .arg(format!("-DGIT_DESC={ver}"))
        .arg(format!("-DGIT_COMMIT={}", git(&["rev-parse", "HEAD"])?));
    if store {
        cmd.arg("-DWIVRN_APK_SUPPORTED_DEVICES=quest2|questpro|quest3|quest3s");
    }
    cmd.args(cmake_args);
    run(cmd)?;
    let mut cmd = Command::new("cmake");
    cmd.arg("--build").arg(&dir);
    run(cmd)?;
    let mut cmd = Command::new("cpack");
    cmd.current_dir(&dir);
    run(cmd)?;

    let src = dir.join("wivrn.apk");
    let kind = if debug {
        "-debug"
    } else if store {
        "-store"
    } else {
        ""
    };
    let signed = debug || key.is_some();
    let dst = target().join("dist").join(format!(
        "onevr-{ver}{kind}{}.apk",
        if signed { "" } else { "-unsigned" }
    ));
    match &key {
        Some(key) => sign(&src, &dst, key)?,
        None => copy(&src, &dst, 0o644)?,
    }
    if !signed {
        eprintln!(
            "xtask: {} is unsigned and {}",
            dst.display(),
            if store {
                "the store refuses it; set ONEVR_STORE_KEYSTORE to sign it"
            } else {
                "cannot be installed; add wivrn/ks.keystore and its password in wivrn/signing_key_password"
            }
        );
    }
    println!("{}", dst.display());
    Ok(())
}

/// The Steam Frame runs SteamOS on arm64, so its headset app is WiVRn's Linux
/// client, built with WiVRn's `frame` preset, and not an APK. It finds its
/// files next to its binary and runs from any folder.
fn frame(args: &[String]) -> Result {
    if let Some(arg) = args.first() {
        return Err(format!("frame: unknown argument {arg}\n\n{USAGE}"));
    }
    // Before the long build: the Frame runs nothing else.
    if env::consts::ARCH != "aarch64" {
        return Err(format!(
            "frame: the Steam Frame needs an arm64 build and this host is {}; build on an arm64 host, such as Valve's steamrt4 arm64 SDK container",
            env::consts::ARCH
        ));
    }
    let ver = version()?;
    let dir = target().join("wivrn-frame");
    let mut cmd = Command::new("cmake");
    cmd.arg("-S")
        .arg(root().join("wivrn"))
        .arg("-B")
        .arg(&dir)
        .args(["--preset", "frame"])
        // as for the APK
        .arg("-DWIVRN_CSS=images/wivrn-release.css")
        .arg(format!(
            "-DFETCHCONTENT_BASE_DIR={}",
            target().join("frame-fetch").display()
        ))
        .arg(format!("-DGIT_DESC={ver}"))
        .arg(format!("-DGIT_COMMIT={}", git(&["rev-parse", "HEAD"])?));
    run(cmd)?;
    let mut cmd = Command::new("cmake");
    cmd.arg("--build").arg(&dir);
    run(cmd)?;

    let dist = target().join("dist");
    let stage = dist.join("frame-root");
    let app = Path::new("onevr-frame");
    remove_dir(&stage)?;
    let mut cmd = Command::new("cmake");
    cmd.arg("--install")
        .arg(&dir)
        .arg("--prefix")
        .arg(stage.join(app));
    run(cmd)?;
    // Steam names a non-Steam game after its binary.
    let bin = stage.join(app).join("bin");
    fs::rename(bin.join("wivrn"), bin.join("onevr"))
        .map_err(|e| format!("renaming {}: {e}", bin.join("wivrn").display()))?;

    let tarball = dist.join(format!("onevr-frame-{ver}-aarch64.tar.gz"));
    pack(&stage, app, &tarball)?;
    remove_dir(&stage)?;
    println!("{}", tarball.display());
    Ok(())
}

fn client(args: &[String]) -> Result {
    if let Some(arg) = args.first() {
        return Err(format!("client: unknown argument {arg}\n\n{USAGE}"));
    }
    let dir = target().join("wivrn-client");
    let prefix = target().join("client-stage");
    let mut cmd = Command::new("cmake");
    cmd.arg("-S")
        .arg(root().join("wivrn"))
        .arg("-B")
        .arg(&dir)
        .args(["-G", "Ninja", "-DCMAKE_BUILD_TYPE=RelWithDebInfo"])
        .arg(format!("-DCMAKE_INSTALL_PREFIX={}", prefix.display()))
        .args([
            "-DCMAKE_INSTALL_LIBDIR=lib",
            "-DWIVRN_BUILD_CLIENT=ON",
            "-DWIVRN_BUILD_SERVER=OFF",
            "-DWIVRN_BUILD_SERVER_LIBRARY=OFF",
            "-DWIVRN_BUILD_WIVRNCTL=OFF",
            "-DWIVRN_BUILD_DASHBOARD=OFF",
        ])
        .arg(format!("-DGIT_DESC={}", version()?))
        .arg(format!("-DGIT_COMMIT={}", git(&["rev-parse", "HEAD"])?));
    run(cmd)?;
    let mut cmd = Command::new("cmake");
    cmd.arg("--build").arg(&dir);
    run(cmd)?;
    let mut cmd = Command::new("cmake");
    cmd.arg("--install").arg(&dir);
    run(cmd)?;
    println!("{}", prefix.join("bin/wivrn").display());
    Ok(())
}

/// A keystore and the alias of its key. apksigner asks for the password without
/// a file that holds it.
struct Key {
    keystore: PathBuf,
    alias: String,
    password_file: Option<PathBuf>,
}

/// The key of the APK from GitHub, which CI writes from its secrets.
fn release_key() -> Option<Key> {
    let wivrn = root().join("wivrn");
    let (keystore, password) = (
        wivrn.join("ks.keystore"),
        wivrn.join("signing_key_password"),
    );
    (keystore.is_file() && password.is_file()).then(|| Key {
        keystore,
        alias: "default_key".into(),
        password_file: Some(password),
    })
}

/// None without ONEVR_STORE_KEYSTORE, for a build that only checks that the
/// store's app still builds.
fn store_key() -> Result<Option<Key>> {
    let Some(keystore) = env::var_os("ONEVR_STORE_KEYSTORE").filter(|k| !k.is_empty()) else {
        return Ok(None);
    };
    let keystore = PathBuf::from(keystore);
    if !keystore.is_file() {
        return Err(format!(
            "ONEVR_STORE_KEYSTORE: {} not found",
            keystore.display()
        ));
    }
    // A key in the tree ends up in a commit sooner or later
    if let (Ok(key), Ok(tree)) = (keystore.canonicalize(), root().canonicalize())
        && key.starts_with(&tree)
    {
        return Err(format!(
            "ONEVR_STORE_KEYSTORE: {} is inside the repository, keep the store key out of it",
            keystore.display()
        ));
    }
    let alias = env::var("ONEVR_STORE_KEY_ALIAS")
        .ok()
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| "onevr".into());
    Ok(Some(Key {
        keystore,
        alias,
        password_file: None,
    }))
}

/// Signs `src` into `dst`. The password is in no argument, environment or log.
fn sign(src: &Path, dst: &Path, key: &Key) -> Result {
    let apksigner = apksigner()?;
    if let Some(dir) = dst.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut cmd = Command::new(&apksigner);
    cmd.arg("sign")
        .arg("--ks")
        .arg(&key.keystore)
        .args(["--ks-key-alias", &key.alias]);
    if let Some(file) = &key.password_file {
        cmd.arg(format!("--ks-pass=file:{}", file.display()));
    }
    cmd.arg("--out").arg(dst).arg(src);
    run(cmd)?;
    // apksigner leaves a v4 signature file next to the APK, which only adb's
    // incremental install reads
    let mut idsig = dst.as_os_str().to_owned();
    idsig.push(".idsig");
    let _ = fs::remove_file(idsig);

    // Also prints the certificate's digests, to compare with the key's
    let mut cmd = Command::new(&apksigner);
    cmd.args(["verify", "--print-certs"]).arg(dst);
    run(cmd)
}

/// apksigner of the newest build-tools in the Android SDK.
fn apksigner() -> Result<PathBuf> {
    Ok(newest(&android_sdk()?.join("build-tools"), "apksigner")?.join("apksigner"))
}

/// The newest NDK in the SDK, or the one in ANDROID_NDK_HOME.
fn android_ndk(sdk: &Path) -> Result<PathBuf> {
    newest(&sdk.join("ndk"), "source.properties").or_else(|e| {
        env::var_os("ANDROID_NDK_HOME")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .ok_or(e)
    })
}

/// The directory in `dir` with the highest version that holds `file`.
fn newest(dir: &Path, file: &str) -> Result<PathBuf> {
    fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.join(file).is_file())
        .max_by_key(|path| version_numbers(path))
        .ok_or_else(|| format!("apk: no {file} in {}", dir.display()))
}

/// The numbers in an SDK directory's name, which sort 9.0.0 before
/// 34.0.0.
fn version_numbers(dir: &Path) -> Vec<u32> {
    dir.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|part| part.parse().ok())
        .collect()
}

fn android_sdk() -> Result<PathBuf> {
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(dir) = env::var_os(var).filter(|d| !d.is_empty()) {
            return Ok(dir.into());
        }
    }
    fs::read_to_string(root().join("wivrn/local.properties"))
        .ok()
        .and_then(|properties| {
            properties
                .lines()
                .find_map(|line| line.trim().strip_prefix("sdk.dir="))
                .map(|dir| PathBuf::from(dir.trim()))
        })
        .ok_or_else(|| {
            "apk: no Android SDK: set ANDROID_HOME, or sdk.dir in wivrn/local.properties".into()
        })
}

/// What the headset and the server must agree on. The protocol version is a
/// hash of the packet types, which these files define; a change to one that
/// keeps the types, such as a comment, is reported too.
const PROTOCOL_FILES: [&str; 6] = [
    "wivrn/common/wivrn_packets.h",
    "wivrn/common/onevr_packets.h",
    "wivrn/common/wivrn_serialization.h",
    "wivrn/common/wivrn_serialization_types.h",
    "wivrn/common/packed_quaternion.h",
    "wivrn/common/smp.h",
];

/// The store reviews every update, so its app is days behind a release. A PC
/// release with another protocol than the store's app has to wait for it.
fn store_check() -> Result {
    let Some(tag) = store_tag()? else {
        return Err(
            "store-check: no store-* tag; tag the commit of the build the store has, such as store-1.0.0"
                .into(),
        );
    };
    let changed = protocol_changes(&tag)?;
    if changed.is_empty() {
        println!(
            "The protocol is the one of {tag}: this tree's PC side works with the store's app"
        );
        return Ok(());
    }
    Err(format!(
        "the protocol may differ from {tag}'s, changed: {}\nBuild the store's app (cargo xtask apk --store), have the store approve it, tag its commit store-<version>, then release the PC side",
        changed.join(", ")
    ))
}

/// The newest store-* tag in HEAD's history.
fn store_tag() -> Result<Option<String>> {
    let out = Command::new("git")
        .current_dir(root())
        .args(["describe", "--tags", "--abbrev=0", "--match", "store-*"])
        .output()
        .map_err(|e| format!("running git: {e}"))?;
    // git fails when no tag matches
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// The protocol files that differ between `tag` and the working tree.
fn protocol_changes(tag: &str) -> Result<Vec<String>> {
    let mut args = vec!["diff", "--name-only", tag, "--"];
    args.extend(PROTOCOL_FILES);
    Ok(git(&args)?.lines().map(str::to_string).collect())
}

fn version() -> Result<String> {
    // latest is the release CI moves to each build of main
    git(&["describe", "--tags", "--always", "--exclude", "latest"])
}

fn git(args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(root())
        .args(args)
        .output()
        .map_err(|e| format!("running git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A cargo command for the workspace in `dir`. Cargo reads `.cargo/config.toml`
/// and `rust-toolchain.toml` from the working directory, not the manifest.
fn cargo(dir: &Path) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(dir);
    for key in CARGO_RUN_ENV {
        cmd.env_remove(key);
    }
    for (key, _) in env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("CARGO_PKG_")) {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn run(mut cmd: Command) -> Result {
    eprintln!("+ {cmd:?}");
    let status = cmd
        .status()
        .map_err(|e| format!("running {:?}: {e}", cmd.get_program()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{:?} failed: {status}", cmd.get_program()))
    }
}

/// Copies `src` (following symlinks) to `dst`. The old file is removed first,
/// so a running server or game keeps its copy.
fn copy(src: &Path, dst: &Path, mode: u32) -> Result {
    if let Some(dir) = dst.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    remove_file(dst)?;
    fs::copy(src, dst).map_err(|e| format!("copying {}: {e}", src.display()))?;
    fs::set_permissions(dst, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("setting mode of {}: {e}", dst.display()))
}

fn write(dst: &Path, contents: &str) -> Result {
    if let Some(dir) = dst.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    fs::write(dst, contents).map_err(|e| format!("writing {}: {e}", dst.display()))
}

/// `s` escaped as a desktop entry string value, which readers unescape first.
/// Only backslashes need it; build() keeps control characters out of the prefix.
fn desktop_string(s: &str) -> String {
    s.replace('\\', "\\\\")
}

/// `arg` as one argument of a desktop entry's Exec key, quoted and escaped as
/// the Desktop Entry spec asks.
fn desktop_exec_arg(arg: &str) -> String {
    const RESERVED: &[char] = &[
        ' ', '\t', '\n', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(',
        ')', '`',
    ];
    let mut quoted = arg.to_string();
    if arg.contains(RESERVED) {
        quoted = String::from('"');
        for c in arg.chars() {
            if matches!(c, '"' | '`' | '$' | '\\') {
                quoted.push('\\');
            }
            quoted.push(c);
        }
        quoted.push('"');
    }
    // %% stands for % whether a reader expands field codes before unquoting
    // (GLib) or after (the spec).
    desktop_string(&quoted.replace('%', "%%"))
}

fn remove_dir(dir: &Path) -> Result {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("removing {}: {e}", dir.display())),
    }
}

/// Removes a file; false if there was none.
fn remove_file(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("removing {}: {e}", path.display())),
    }
}

fn absolute(path: &str) -> Result<PathBuf> {
    std::path::absolute(path).map_err(|e| format!("{path}: {e}"))
}

fn value<'a>(it: &mut impl Iterator<Item = &'a String>, flag: &str) -> Result<&'a str> {
    it.next()
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} needs a value"))
}

/// Builds and installs into target/stage, then becomes its onevr
fn run_staged(args: &[String]) -> Result {
    use std::os::unix::process::CommandExt;

    let (build_args, onevr_args) = match args.iter().position(|a| a == "--") {
        Some(i) => (&args[..i], &args[i + 1..]),
        None => (args, &[][..]),
    };
    if build_args.iter().any(|a| a == "--prefix") {
        return Err("run: always uses target/stage as the prefix".into());
    }
    let stage = target().join("stage");
    let mut b = strings(&["--prefix", &stage.to_string_lossy()]);
    b.extend_from_slice(build_args);
    build(&b)?;
    install(&[])?;
    let onevr = stage.join("bin/onevr");
    let err = Command::new(&onevr).args(onevr_args).exec();
    Err(format!("running {}: {err}", onevr.display()))
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_tools_versions_sort_by_number() {
        let mut dirs = ["9.0.0", "34.0.0", "35.0.0-rc1", "33.0.2"].map(PathBuf::from);
        dirs.sort_by_key(|dir| version_numbers(dir));
        assert_eq!(
            dirs.map(|dir| dir.display().to_string()),
            ["9.0.0", "33.0.2", "34.0.0", "35.0.0-rc1"]
        );
    }

    #[test]
    fn desktop_exec_args() {
        assert_eq!(
            desktop_exec_arg("/opt/onevr/bin/onevr"),
            "/opt/onevr/bin/onevr"
        );
        assert_eq!(
            desktop_exec_arg("/home/Jane Doe/onevr/bin/onevr"),
            r#""/home/Jane Doe/onevr/bin/onevr""#
        );
        assert_eq!(
            desktop_exec_arg("/opt/100%/bin/onevr"),
            "/opt/100%%/bin/onevr"
        );
        // the spec's examples: \\$ for a dollar sign, \\\\ for a backslash
        assert_eq!(
            desktop_exec_arg("/opt/a$b/bin/onevr"),
            r#""/opt/a\\$b/bin/onevr""#
        );
        assert_eq!(
            desktop_exec_arg(r"/opt/a\b/bin/onevr"),
            r#""/opt/a\\\\b/bin/onevr""#
        );
    }
}
