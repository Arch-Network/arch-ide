//! Apply the same build isolation the compile server uses, then exec a command.
//! Used by local isolation tests.

#[path = "../link_local.rs"]
mod link_local;
#[path = "../sandbox.rs"]
mod sandbox;

use std::env;
use std::os::unix::process::CommandExt;
use std::process::Command;

fn main() {
    let mut args = env::args().skip(1);
    let uid: u32 = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| {
            eprintln!("usage: arch-sandbox-run <uid> <project-dir> <command> [args...]");
            std::process::exit(2);
        });
    let project = args.next().unwrap_or_else(|| {
        eprintln!("missing project dir");
        std::process::exit(2);
    });
    let program = args.next().unwrap_or_else(|| {
        eprintln!("missing command");
        std::process::exit(2);
    });
    let rest: Vec<String> = args.collect();

    if let Err(err) = sandbox::init() {
        eprintln!("isolation unavailable: {err}");
        std::process::exit(1);
    }

    let sandbox = sandbox::BuildSandbox {
        uid,
        gid: uid,
        project_dir: project.into(),
    };
    let mut cmd = Command::new(program);
    cmd.args(rest);
    // configure_command is defined for tokio::process::Command. Apply the
    // child setup directly so this helper stays a plain process.
    let project_dir = sandbox.project_dir.clone();
    unsafe {
        cmd.pre_exec(move || sandbox::apply_for_test(uid, uid, &project_dir));
    }
    let err = cmd.exec();
    eprintln!("exec failed: {err}");
    std::process::exit(1);
}
