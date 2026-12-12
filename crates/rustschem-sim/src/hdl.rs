// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Bounded black-box HDL tools. No native OSDI is loaded in the editor process.
use crate::plugin::{BoundedExit, run_bounded};
use regex::Regex;
use rustschem_core::{
    SchemError, SchemResult,
    v2::{Cell, RtlSource, canonical, digest, invalid},
};
use rustschem_formats::{
    hdl::{rtl_interface, strip_comments},
    pdk::{PdkKind, ProcessCorner, resolve_pdk_context},
};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

fn io(e: std::io::Error) -> SchemError {
    SchemError::Io(e.to_string())
}
pub fn discover(env_key: &str, module: &str, bin: &str) -> Option<PathBuf> {
    if let Some(p) = env::var_os(env_key) {
        return PathBuf::from(p).canonicalize().ok();
    }
    let exe = env::current_exe().ok();
    for start in env::current_dir().into_iter().chain(exe.clone()) {
        for dir in start.ancestors() {
            let p = dir
                .join(".work/target")
                .join(module)
                .join("release")
                .join(bin);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Some(dir) = exe.as_deref().and_then(Path::parent)
        && dir.join(bin).is_file()
    {
        return Some(dir.join(bin));
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(bin))
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
}
fn run(cmd: Command) -> SchemResult<String> {
    let program = cmd.get_program().to_string_lossy().to_string();
    match run_bounded(cmd, Duration::from_secs(60), 16 * 1024 * 1024, &|| false)? {
        BoundedExit::Exited {
            code: 0, stdout, ..
        } => String::from_utf8(stdout).map_err(|e| invalid(e.to_string())),
        BoundedExit::Exited {
            code,
            stdout,
            stderr,
        } => Err(SchemError::SimFailed(format!(
            "{program} exited {code}: {} {}",
            String::from_utf8_lossy(&stderr),
            String::from_utf8_lossy(&stdout)
        ))),
        other => Err(SchemError::SimFailed(format!("{program}: {other:?}"))),
    }
}

/// Ordered source closure, including local overrides of built-in VAMS headers.
/// Missing or computed includes cannot safely reuse a stale compilation.
pub fn source_hash(
    files: &[PathBuf],
    dirs: &[PathBuf],
    defines: &[String],
    params: &[String],
) -> SchemResult<String> {
    let includes = Regex::new(r#"`include\s+("[^"]+"|\S+)"#).unwrap();
    let mut stack: Vec<_> = files.iter().cloned().rev().collect();
    let mut seen = BTreeSet::new();
    let mut contents = vec![];
    let mut total = 0u64;
    while let Some(file) = stack.pop() {
        let path = file.canonicalize().map_err(io)?;
        if !seen.insert(path.clone()) {
            continue;
        }
        total += path.metadata().map_err(io)?.len();
        if total > 64 * 1024 * 1024 || seen.len() > 4096 {
            return Err(invalid("HDL source budget exceeded"));
        }
        let src = fs::read_to_string(&path).map_err(io)?;
        contents.push((
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            digest(&src),
        ));
        let cleaned = strip_comments(&src);
        let mut next = Vec::new();
        for m in includes.captures_iter(&cleaned) {
            let name = m[1]
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .ok_or_else(|| invalid("computed includes are unsupported"))?;
            let found = path
                .parent()
                .into_iter()
                .chain(dirs.iter().map(PathBuf::as_path))
                .map(|d| d.join(name))
                .find(|p| p.is_file());
            if let Some(p) = found {
                next.push(p)
            } else if !matches!(name, "disciplines.vams" | "constants.vams") {
                return Err(invalid(format!("unresolved include {name}")));
            }
        }
        stack.extend(next.into_iter().rev());
    }
    Ok(digest(canonical(&(
        "rustschem.sources.v1",
        contents,
        defines,
        params,
    ))?))
}

fn liberty() -> Option<PathBuf> {
    if let Some(lib) = env::var_os("RUSTSYS_LIB") {
        return Some(lib.into());
    }
    let ctx = resolve_pdk_context(Some(PdkKind::IhpSg13g2), ProcessCorner::Tt);
    let path = Path::new(ctx.include_lines.first()?.split('\'').nth(1)?);
    let lib = path
        .ancestors()
        .nth(4)?
        .join("libs.ref/sg13g2_stdcell/lib/sg13g2_stdcell_typ_1p20V_25C.lib");
    lib.is_file().then_some(lib)
}
pub fn inspect_rtl(dir: &Path, top: &str, mut source: RtlSource) -> SchemResult<Cell> {
    let sys = discover("RUSTSYS_BIN", "RustSys", "rustsys")
        .ok_or_else(|| SchemError::SimUnavailable("rustsys".into()))?;
    let paths = |names: &[String]| names.iter().map(|n| dir.join(n)).collect::<Vec<_>>();
    let files = paths(&source.files);
    let includes = paths(&source.includes);
    source.rtl_sources_sha256 = source_hash(&files, &includes, &source.defines, &source.params)?;
    let scratch = tempfile::tempdir().map_err(io)?;
    // RustSim has no command-line parameter overrides. Elaborate the same
    // specialization through a private, stimulus-free instantiation.
    let wrapper = !source.params.is_empty();
    let command = |exe: &Path, action: &str| {
        let mut cmd = Command::new(exe);
        cmd.current_dir(scratch.path()).args([
            action,
            "--top",
            if wrapper && action == "run" {
                "__rustschem_probe"
            } else {
                top
            },
            "--format",
            "json",
            "--threads",
            "1",
        ]);
        for v in &source.defines {
            cmd.arg(if action == "run" { "--define" } else { "-D" })
                .arg(v);
        }
        for p in &includes {
            cmd.arg(if action == "run" { "--include" } else { "-I" })
                .arg(p);
        }
        if action != "run" {
            for v in &source.params {
                cmd.arg("-P").arg(v);
            }
        }
        cmd.args(&files);
        cmd
    };
    let json = run(command(&sys, "inspect-interface"))?;
    if wrapper {
        let assignments = source
            .params
            .iter()
            .map(|arg| {
                let (key, value) = arg
                    .split_once('=')
                    .ok_or_else(|| invalid("expected parameter assignment"))?;
                Ok(format!(".{key}({value})"))
            })
            .collect::<SchemResult<Vec<_>>>()?
            .join(", ");
        fs::write(
            scratch.path().join("probe.sv"),
            format!("module __rustschem_probe; {top} #({assignments}) dut(); endmodule\n"),
        )
        .map_err(io)?;
    }
    source.rtl_sim_supported = discover("RUSTSIM_BIN", "RustSim", "rustsim").map(|sim| {
        let mut cmd = command(&sim, "run");
        if wrapper {
            cmd.arg("probe.sv");
        }
        cmd.args([
            "--max-time-ps",
            "1",
            "--max-events",
            "100000",
            "--max-vcd-bytes",
            "1024",
        ]);
        run(cmd)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .is_some_and(|v| v["ok"] == true)
    });
    source.synthesis_supported = liberty().map(|lib| {
        let mut cmd = command(&sys, "synth");
        cmd.arg("--lib").arg(lib).args(["--out", "probe.v"]);
        run(cmd).is_ok() && scratch.path().join("probe.v").is_file()
    });
    rtl_interface(top, &json, source)
}

#[derive(Debug, serde::Serialize)]
pub struct CachedModel {
    pub path: PathBuf,
    pub cache_key: String,
    pub cache_hit: bool,
    pub sources_sha256: String,
    pub osdi_sha256: String,
}
pub fn compile_va(
    file: &Path,
    dirs: &[PathBuf],
    defines: &[String],
    cache: &Path,
) -> SchemResult<CachedModel> {
    compile_with(file, dirs, defines, cache, run)
}

fn compile_with(
    file: &Path,
    dirs: &[PathBuf],
    defines: &[String],
    cache: &Path,
    invoke: impl FnOnce(Command) -> SchemResult<String>,
) -> SchemResult<CachedModel> {
    let exe = discover("OPENVAF_BIN", "OpenVAF", "openvaf-r")
        .ok_or_else(|| SchemError::SimUnavailable("openvaf-r".into()))?;
    let target = format!(
        "{}-{}",
        env::consts::ARCH,
        match env::consts::OS {
            "macos" => "apple-darwin",
            "linux" => "unknown-linux",
            "windows" => "pc-windows",
            _ => return Err(invalid("unknown OpenVAF target")),
        }
    );
    let source = source_hash(&[file.to_owned()], dirs, defines, &[])?;
    let compiler = digest(fs::read(&exe).map_err(io)?);
    let abi = env::var("OPENVAF_OSDI_ABI").unwrap_or_else(|_| "0.4".into());
    let args = ["--target", &target, "--interface", "OSDI", "-O", "3"];
    let key = digest(canonical(&(
        "rustschem.osdi-cache.v1",
        &source,
        defines,
        args,
        compiler,
        abi,
    ))?);
    fs::create_dir_all(cache).map_err(io)?;
    let path = cache.join(format!("{}.osdi", &key[7..]));
    let receipt = path.with_extension("sha256");
    if let (Ok(bytes), Ok(expected)) = (fs::read(&path), fs::read_to_string(&receipt))
        && !bytes.is_empty()
        && digest(bytes) == expected
    {
        return Ok(CachedModel {
            path,
            cache_key: key,
            cache_hit: true,
            sources_sha256: source,
            osdi_sha256: expected,
        });
    }
    let tmp = tempfile::Builder::new()
        .prefix("openvaf-")
        .tempdir_in(cache)
        .map_err(io)?;
    let out = tmp.path().join("model.osdi");
    let mut cmd = Command::new(exe);
    for d in dirs {
        cmd.arg("-I").arg(d);
    }
    for d in defines {
        cmd.arg("-D").arg(d);
    }
    cmd.args(args).arg(file).arg("-o").arg(&out);
    invoke(cmd)?;
    let bytes = fs::read(&out).map_err(io)?;
    if bytes.is_empty() {
        return Err(invalid("OpenVAF emitted an empty library"));
    }
    let osdi_sha256 = digest(&bytes);
    let checksum = tmp.path().join("model.sha256");
    fs::write(&checksum, &osdi_sha256).map_err(io)?;
    fs::rename(out, &path).map_err(io)?;
    fs::rename(checksum, receipt).map_err(io)?;
    Ok(CachedModel {
        path,
        cache_key: key,
        cache_hit: false,
        sources_sha256: source,
        osdi_sha256,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn osdi_warm_cache_and_nested_include_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("model.va");
        let nested = dir.path().join("nested.vams");
        fs::write(&file,"`include \"disciplines.vams\"\n`include \"params.vams\"\nmodule linear(a,b); inout a,b; electrical a,b; analog I(a,b) <+ V(a,b)*`G; endmodule\n").unwrap();
        fs::write(dir.path().join("params.vams"), "`include \"nested.vams\"\n").unwrap();
        fs::write(&nested, "`define G 2.0\n").unwrap();
        let cache = dir.path().join("cache");
        let cold = compile_va(&file, &[], &[], &cache).unwrap();
        assert!(!cold.cache_hit);
        let start = std::time::Instant::now();
        let warm = compile_with(&file, &[], &[], &cache, |_| {
            panic!("compiler invoked on cache hit")
        })
        .unwrap();
        eprintln!(
            "OSDI warm lookup {:.3} ms, compiler calls 0",
            start.elapsed().as_secs_f64() * 1000.
        );
        assert!(warm.cache_hit);
        assert_eq!(cold.osdi_sha256, warm.osdi_sha256);
        fs::write(&nested, "`define G 3.0\n").unwrap();
        let changed = compile_va(&file, &[], &[], &cache).unwrap();
        assert_ne!(changed.cache_key, cold.cache_key);
        assert!(!changed.cache_hit);
        fs::write(&changed.path, "corrupt").unwrap();
        assert!(!compile_va(&file, &[], &[], &cache).unwrap().cache_hit);
    }
}
