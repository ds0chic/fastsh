use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc_exe() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("FASTSH_DESKTOP_RC") {
        let path = PathBuf::from(explicit);
        return path.is_file().then_some(path);
    }
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = std::fs::read_dir(kits_bin).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|v| v.path()))
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    for ver in versions {
        let candidate = ver.join("x64").join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-env-changed=FASTSH_DESKTOP_RC");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        eprintln!("error: Windows SDK rc.exe not found on PATH or under Windows Kits\\10\\bin");
        std::process::exit(1);
    };

    let Ok(out_dir) = std::env::var("OUT_DIR") else {
        eprintln!("error: OUT_DIR environment variable is not set");
        std::process::exit(1);
    };
    let res_path = PathBuf::from(out_dir).join("app.res");

    let status = match Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .current_dir("assets")
        .arg("app.rc")
        .status()
    {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error: failed to execute {}: {err}", rc_exe.display());
            std::process::exit(1);
        }
    };

    if !status.success() {
        eprintln!("error: rc.exe exited with status {status}");
        std::process::exit(1);
    }

    println!("cargo:rustc-link-arg={}", res_path.display());
}
