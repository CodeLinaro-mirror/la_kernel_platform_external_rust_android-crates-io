use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::{env, io, process, str};

use anyhow::{Context, Result, anyhow};
use walkdir::WalkDir;

fn main() -> Result<()> {
    unsafe { env::set_var("LANG", "C") }; // Avoid locale-related issues here and in child processes.

    let target = env::var("TARGET").context("Environment variable 'TARGET' was not defined")?;

    let target_is_linux = target.contains("-linux-") || target.ends_with("-linux");
    if !target_is_linux || target.ends_with("-kernel") {
        return Ok(()); // Nothing to build for this architecture.
    }

    let out_dir = env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .context("Environment variable 'OUT_DIR' was not defined")?;

    println!("cargo:root={}", path_to_str(&out_dir)?);

    let sysroot = target_env_var_os("SYSROOT", &target).map(PathBuf::from);

    let explicit_static = get_static_linking(&target);
    let compiler_search_paths = get_compiler_search_paths(&target, sysroot.as_deref())?;

    let include_path = find_and_output_include_dir(&compiler_search_paths.include_paths)?;
    find_and_output_lib_dir(&compiler_search_paths.link_paths, &target, explicit_static)?;

    generate_bindings(&target, sysroot.as_deref(), &out_dir, &include_path)
}

#[cfg(feature = "static")]
fn get_static_linking(target: &str) -> Option<bool> {
    target_env_var_os("SELINUX_STATIC", target)
        .map(|v| v == "1" || v == "true")
        .or_else(|| Some(true))
}

#[cfg(not(feature = "static"))]
fn get_static_linking(target: &str) -> Option<bool> {
    target_env_var_os("SELINUX_STATIC", target).map(|v| v == "1" || v == "true")
}

fn get_compiler_search_paths(target: &str, sysroot: Option<&Path>) -> Result<CompilerSearchPaths> {
    let explicit_path = target_env_var_os("SELINUX_PATH", target).map(PathBuf::from);

    let mut include_dir = target_env_var_os("SELINUX_INCLUDE_DIR", target).map(PathBuf::from);
    let mut link_dir = target_env_var_os("SELINUX_LIB_DIR", target).map(PathBuf::from);

    for &name in &["CC", "CFLAGS"] {
        target_env_var_os(name, target);
    }

    if let Some(explicit_path) = explicit_path {
        if include_dir.is_none() {
            include_dir = Some(explicit_path.join("include"));
        }

        if link_dir.is_none() {
            link_dir = Some(explicit_path.join("lib"));
        }
    }

    CompilerSearchPaths::new(sysroot, include_dir, link_dir)
}

fn path_to_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("Path is not valid UTF-8: {}", path.display()))
}

#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)]
fn os_str_from_bytes(bytes: &[u8]) -> Result<Cow<'_, OsStr>> {
    use std::os::unix::ffi::OsStrExt;

    Ok(Cow::Borrowed(OsStr::from_bytes(bytes)))
}

#[cfg(windows)]
fn os_str_from_bytes(bytes: &[u8]) -> Result<Cow<'_, OsStr>> {
    // On Windows, we assume UTF-8 encoding.
    str::from_utf8(bytes)
        .map(OsStr::new)
        .map(Cow::Borrowed)
        .map_err(|_| anyhow!("Failed to parse path"))
}

fn canonicalize_path(path: impl AsRef<Path>) -> Result<PathBuf> {
    let path = path.as_ref();

    dunce::canonicalize(path)
        .with_context(|| format!("Failed to canonicalize path: {}", path.display()))
}

#[derive(Debug)]
struct CompilerSearchPaths {
    include_paths: Vec<PathBuf>,
    link_paths: Vec<PathBuf>,
}

impl CompilerSearchPaths {
    fn new(
        sysroot: Option<&Path>,
        include_dir: Option<PathBuf>,
        link_dir: Option<PathBuf>,
    ) -> Result<Self> {
        let include_paths = Self::get_compiler_include_paths(sysroot, include_dir)
            .context("Failed to discover default compiler search paths")?;

        let link_paths = Self::get_compiler_link_paths(sysroot, link_dir)
            .context("Failed to discover default linker search paths")?;

        Ok(CompilerSearchPaths {
            include_paths,
            link_paths,
        })
    }

    fn get_compiler_include_paths(
        sysroot: Option<&Path>,
        include_dir: Option<PathBuf>,
    ) -> Result<Vec<PathBuf>> {
        let mut compiler_builder = cc::Build::new();

        if let Some(sysroot) = sysroot.map(Path::as_os_str).map(OsStr::to_str) {
            let sysroot = sysroot.context("SYSROOT is not encoded in UTF-8")?;
            compiler_builder.flag(format!("--sysroot={sysroot}"));
        }

        if let Some(include_dir) = include_dir.as_deref() {
            compiler_builder.include(include_dir);
        }

        let mut cmd = compiler_builder
            .flag("-E")
            .flag("-v")
            .flag("-x")
            .flag("c")
            .get_compiler()
            .to_command();

        let output = cmd
            .arg("-") // stdin
            .stdin(process::Stdio::null())
            .stdout(process::Stdio::null())
            .stderr(process::Stdio::piped())
            .spawn()
            .with_context(|| format!("Failed to run C compiler: {cmd:?}"))?
            .wait_with_output()
            .with_context(|| format!("C compiler failed: {cmd:?}"))?;

        if !output.status.success() {
            return Err(anyhow!("C compiler failed: {cmd:?}"));
        }

        let mut paths = Vec::with_capacity(8);

        if let Some(include_dir) = include_dir {
            paths.push(include_dir);
        }

        output
            .stderr
            .split(|&b| b == b'\n' || b == b'\r')
            .skip_while(|&line| line != b"#include <...> search starts here:")
            .skip(1)
            .take_while(|&line| line != b"End of search list.")
            .map(<[u8]>::trim_ascii_start)
            .map(|line| os_str_from_bytes(line).and_then(canonicalize_path))
            .try_for_each(|path| -> Result<()> {
                let path = path?;
                paths.push(path);
                Ok(())
            })?;

        paths.dedup();
        Ok(paths)
    }

    fn get_compiler_link_paths(
        sysroot: Option<&Path>,
        link_dir: Option<PathBuf>,
    ) -> Result<Vec<PathBuf>> {
        let mut compiler_builder = cc::Build::new();

        if let Some(sysroot) = sysroot.map(Path::as_os_str).map(OsStr::to_str) {
            let sysroot = sysroot.context("SYSROOT is not encoded in UTF-8")?;
            compiler_builder.flag(format!("--sysroot={sysroot}"));
        }

        if let Some(link_dir) = link_dir.as_deref() {
            compiler_builder.flag("-L").flag(link_dir);
        }

        let mut cmd = compiler_builder
            .flag("-v")
            .flag("-print-search-dirs")
            .get_compiler()
            .to_command();

        let output = cmd
            .stdout(process::Stdio::piped())
            .stderr(process::Stdio::null())
            .spawn()
            .with_context(|| format!("Failed to run C compiler: {cmd:?}"))?
            .wait_with_output()
            .with_context(|| format!("C compiler failed: {cmd:?}"))?;

        if !output.status.success() {
            return Err(anyhow!("C compiler failed: {cmd:?}"));
        }

        let mut paths = Vec::with_capacity(8);

        if let Some(link_dir) = link_dir {
            paths.push(link_dir);
        }

        let mut append_path = |path: PathBuf| {
            // Ignore non-existent paths.
            if let Ok(path) = canonicalize_path(&path) {
                paths.push(path);
                //} else {
                //    println!("cargo:warning=C compiler link path does not exist: {}", path.display());
            }
        };

        if let Some(lib_paths) = env::var_os("LIBRARY_PATH") {
            println!("cargo:rerun-if-env-changed=LIBRARY_PATH");

            env::split_paths(&lib_paths).for_each(&mut append_path);
        }

        let path_list = output
            .stdout
            .split(|&b| b == b'\n' || b == b'\r')
            .find_map(|line| line.strip_prefix(b"libraries:"))
            .map(|line| {
                let line = line.trim_ascii_start();
                line.strip_prefix(b"=").unwrap_or(line)
            })
            .ok_or_else(|| anyhow!("Compiler search directories format is unrecognized"))
            .and_then(os_str_from_bytes)?;

        env::split_paths(&path_list).for_each(&mut append_path);

        paths.dedup();
        Ok(paths)
    }
}

fn target_env_var_os(name: &str, target: &str) -> Option<OsString> {
    rerun_if_env_changed(name, target);

    let target_underscores = target.replace('-', "_");

    env::var_os(format!("{name}_{target}"))
        .or_else(|| env::var_os(format!("{name}_{target_underscores}")))
        .or_else(|| env::var_os(format!("TARGET_{name}")))
        .or_else(|| env::var_os(name))
}

fn rerun_if_env_changed(name: &str, target: &str) {
    let target_underscores = target.replace('-', "_");

    println!("cargo:rerun-if-env-changed={name}_{target}");
    println!("cargo:rerun-if-env-changed={name}_{target_underscores}");
    println!("cargo:rerun-if-env-changed=TARGET_{name}");
    println!("cargo:rerun-if-env-changed={name}");
}

fn rerun_if_dir_changed(dir: &Path) -> Result<()> {
    for file in WalkDir::new(dir).follow_links(false).same_file_system(true) {
        let file =
            file.with_context(|| format!("Failed to list directory contents: {}", dir.display()))?;

        println!("cargo:rerun-if-changed={}", file.path().display());
    }
    Ok(())
}

fn find_and_output_include_dir(include_paths: &[PathBuf]) -> Result<PathBuf> {
    let include_path = find_file_in_dirs("selinux/selinux.h", include_paths)
        .context("Failed to find 'selinux/selinux.h'. Please make sure the C header files of libselinux are installed and accessible")?;

    rerun_if_dir_changed(&include_path.join("selinux"))?;

    println!("cargo:include={}", path_to_str(&include_path)?);

    Ok(include_path)
}

fn output_lib_dir(dir: &Path, file: &Path, static_lib: bool) -> Result<()> {
    println!("cargo:rerun-if-changed={}", file.display());

    println!("cargo:lib={}", path_to_str(dir)?);

    println!("cargo:rustc-link-search=native={}", path_to_str(dir)?);

    println!(
        "cargo:rustc-link-lib={}=selinux",
        if static_lib { "static" } else { "dylib" }
    );
    Ok(())
}

fn find_and_output_lib_dir(
    link_paths: &[PathBuf],
    target: &str,
    explicit_static: Option<bool>,
) -> Result<()> {
    let lib_configs = match explicit_static {
        Some(false) => vec![false],

        Some(true) => vec![true],

        None => {
            if target.contains("-musl") {
                vec![true, false]
            } else {
                vec![false, true]
            }
        }
    };

    for static_lib in lib_configs {
        let file_name = format!("libselinux{}", if static_lib { ".a" } else { ".so" });

        if let Ok(lib_path) = find_file_in_dirs(&file_name, link_paths) {
            return output_lib_dir(&lib_path, &lib_path.join(&file_name), static_lib);
        }

        if let Some(link_path) = link_paths.first() {
            let triplet = target.replace("-unknown-", "-").replace("-none-", "-");

            for &lib_dir in &[link_path, &link_path.join(target), &link_path.join(triplet)] {
                let lib_path = lib_dir.join(&file_name);
                if let Ok(md) = lib_path.metadata()
                    && md.is_file()
                {
                    return output_lib_dir(lib_dir, &lib_path, static_lib);
                }
            }
        }
    }

    println!("cargo:warning=Failed to find static or shared library directory");
    Ok(())
}

// See: https://github.com/rust-lang/rust-bindgen/issues/2136
fn translate_rustc_target_to_clang(rustc_target: &str) -> Cow<'_, str> {
    if let Some(suffix) = rustc_target.strip_prefix("riscv32") {
        let suffix = suffix.trim_start_matches(|c| c != '-');
        Cow::Owned(format!("riscv32{suffix}"))
    } else if let Some(suffix) = rustc_target.strip_prefix("riscv64") {
        let suffix = suffix.trim_start_matches(|c| c != '-');
        Cow::Owned(format!("riscv64{suffix}"))
    } else if let Some(suffix) = rustc_target.strip_prefix("aarch64-apple-") {
        Cow::Owned(format!("arm64-apple-{suffix}"))
    } else if let Some(prefix) = rustc_target.strip_suffix("-espidf") {
        Cow::Owned(format!("{prefix}-elf"))
    } else {
        Cow::Borrowed(rustc_target)
    }
}

fn generate_bindings(
    target: &str,
    sysroot: Option<&Path>,
    out_dir: &Path,
    include_path: &Path,
) -> Result<()> {
    let clang_target = translate_rustc_target_to_clang(target);

    let mut builder = bindgen::Builder::default()
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .default_enum_style(bindgen::EnumVariation::ModuleConsts)
        .default_macro_constant_type(bindgen::MacroTypeVariation::Signed)
        .size_t_is_usize(true)
        .derive_debug(true)
        .derive_copy(true)
        .derive_eq(true)
        .derive_ord(true)
        .impl_debug(true)
        .no_partialeq("^avc_([_a-zA-Z0-9]+)_callback$") // Do not compare function pointers.
        .clang_arg(format!("--target={clang_target}"))
        .clang_args(&["-I", path_to_str(include_path)?]);

    if let Some(sysroot) = sysroot.map(Path::as_os_str).map(OsStr::to_str) {
        let sysroot = sysroot.context("SYSROOT is not encoded in UTF-8")?;
        builder = builder.clang_arg(format!("--sysroot={sysroot}"));
    }

    // Do not expose deprecated functions.
    for &blacklisted_function in &[
        "(avc_init|security_load_booleans|checkPasswdAccess|rpm_execcon)",
        "selinux_(booleans_path|users_path|check_passwd_access)",
        "security_compute_user(_raw)?",
        "sid(get|put)",
        "matchpathcon(_init|_init_prefix|_fini|_index)?",
    ] {
        builder = builder.blocklist_function(blacklisted_function);
    }

    // Do not expose deprecated types.
    for &type_re in &["security_context_t", "^__u?int[0-9]+_t$"] {
        builder = builder.blocklist_type(type_re);
    }

    // Expose documented functions.
    for &function in &[
        "(f|l)?(g|s)et(file|exec|fscreate|keycreate|sockcreate|peer|pid|prev)?con(_raw)?",
        "freecon(ary)?",
        "(set_)?match(path|media)con(_.+)?",
        "(is_)?(security|selabel|selinux|avc|context)_.+",
        "(init|fini|set)_selinuxmnt",
        "get_(default|ordered)_(context|type).*",
        "(string|mode)_to_(security_class|av_perm)",
        "getseuser(byname)?",
        "manual_user_enter_context",
        "print_access_vector",
        "query_user_context",
    ] {
        builder = builder.allowlist_function(function);
    }

    // Expose documented types and constants.
    builder = builder
        .allowlist_type("(security|selinux|access|av|avc|SEL)_.+")
        .allowlist_var("(SELINUX|SELABEL|MATCHPATHCON|SECSID|AVC)_.+");

    // Include all SELinux headers.
    builder = builder.header("src/selinux-sys.h");

    // Define macros to include headers that actually exist.
    for &optional_header in &["restorecon.h", "get_context_list.h", "get_default_type.h"] {
        let path = include_path.join("selinux").join(optional_header);
        if let Ok(md) = path.metadata()
            && md.file_type().is_file()
        {
            let mut def = format!("SELINUX_SYS_{}", optional_header.replace('.', "_"));
            def.make_ascii_uppercase();
            builder = builder.clang_args(&["-D", &def]);
        }
    }

    let bindings = builder
        .generate()
        .context("Failed to generate Rust bindings for 'selinux/selinux.h' and other headers")?;

    bindings
        .write_to_file(out_dir.join("selinux-sys.rs"))
        .context("Failed to write 'selinux-sys.rs'")
}

fn find_file_in_dirs(path_suffix: &str, dirs: &[PathBuf]) -> Result<PathBuf> {
    for dir in dirs {
        if let Ok(md) = dir.join(path_suffix).metadata()
            && md.file_type().is_file()
        {
            return Ok(dir.clone());
        }
    }

    Err(io::Error::from(io::ErrorKind::NotFound)).with_context(|| format!("File: {path_suffix}"))
}
