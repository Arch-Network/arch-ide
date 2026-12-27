#!/usr/bin/env python3
"""Exercise compile isolation against a local compile server.

The server under test must already be listening on BASE_URL. Tests submit
dummy projects only.
"""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.request
import uuid

BASE_URL = os.environ.get("BASE_URL", "http://127.0.0.1:8080")
TIMEOUT_SECS = int(os.environ.get("BUILD_WAIT_SECS", "600"))

NATIVE_LIB = """use arch_program::{
    account::AccountInfo,
    entrypoint,
    program_error::ProgramError,
    pubkey::Pubkey,
};

entrypoint!(process_instruction);

pub fn process_instruction(
    _program_id: &Pubkey,
    _accounts: &[AccountInfo],
    _instruction_data: &[u8],
) -> Result<(), ProgramError> {
    Ok(())
}
"""

SATELLITE_LIB = """use arch_satellite_lang::prelude::*;

declare_id!("1111111111111111111111111111111111111111111111111111111111111111");

#[program]
pub mod counter {
    use super::*;

    pub fn initialize(ctx: Context<Initialize>) -> Result<()> {
        let counter = &mut ctx.accounts.counter;
        counter.count = 0;
        counter.authority = ctx.accounts.user.key();
        Ok(())
    }
}

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(init, payer = user, space = 8 + 8 + 32)]
    pub counter: Account<'info, Counter>,
    #[account(mut)]
    pub user: Signer<'info>,
    pub system_program: Program<'info, System>,
}

#[account]
pub struct Counter {
    pub count: u64,
    pub authority: Pubkey,
}
"""


def request(method: str, path: str, payload: dict | None = None) -> tuple[int, bytes]:
    data = None if payload is None else json.dumps(payload).encode()
    req = urllib.request.Request(
        BASE_URL + path,
        data=data,
        method=method,
        headers={"Content-Type": "application/json", "Accept": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status, resp.read()
    except urllib.error.HTTPError as err:
        return err.code, err.read()


def wait_build(build_uuid: str) -> dict:
    deadline = time.time() + TIMEOUT_SECS
    while time.time() < deadline:
        status, body = request("GET", f"/build/status/{build_uuid}")
        if status != 200:
            time.sleep(1)
            continue
        info = json.loads(body)
        if info.get("status") in {"success", "failed"}:
            return info
        time.sleep(1)
    raise AssertionError(f"build {build_uuid} did not finish")


def start_build(program_name: str, source: str, framework: str, build_uuid: str | None = None) -> str:
    build_uuid = build_uuid or str(uuid.uuid4())
    status, body = request(
        "POST",
        "/build",
        {
            "program_name": program_name,
            "files": [["/src/lib.rs", source]],
            "uuid": build_uuid,
            "framework": framework,
        },
    )
    if status != 200:
        raise AssertionError(f"build request failed: {status} {body!r}")
    return build_uuid


def observe_build_uid() -> str | None:
    container = os.environ.get("CONTAINER")
    if not container:
        return None
    import subprocess

    deadline = time.time() + 20
    while time.time() < deadline:
        top = subprocess.run(
            ["docker", "top", container, "-eo", "pid,uid,cmd"],
            capture_output=True,
            text=True,
        )
        for line in top.stdout.splitlines():
            if "cargo-build-sbf" in line or "rustc" in line:
                parts = line.split()
                if len(parts) >= 2:
                    return parts[1]
        time.sleep(0.2)
    return None


def check(name: str, condition: bool, detail: str = "") -> None:
    if condition:
        print(f"PASS {name}")
        return
    print(f"FAIL {name} {detail}")
    raise SystemExit(1)


def main() -> None:
    status, body = request("GET", "/health")
    check("health", status == 200 and body == b"OK", f"{status} {body!r}")

    marker = f"marker-{uuid.uuid4()}"
    owner = str(uuid.uuid4())
    owner_src = NATIVE_LIB + f"\n// {marker}\n"
    started = time.time()
    owner_id = start_build("owner_prog", owner_src, "native", owner)
    observed_uid = observe_build_uid()
    owner_result = wait_build(owner_id)
    print(f"TIME native_build_secs={time.time() - started:.1f}")
    if os.environ.get("CONTAINER"):
        check(
            "build_does_not_run_as_root",
            observed_uid is not None and observed_uid not in {"0", "root"},
            f"observed uid {observed_uid}",
        )
    check(
        "native_build_succeeds",
        owner_result.get("status") == "success",
        owner_result.get("stderr") or "",
    )

    deploy_status, deploy_body = request("GET", f"/deploy/{owner}/owner_prog")
    check("deploy_returns_binary", deploy_status == 200 and len(deploy_body) > 4, str(deploy_status))

    started = time.time()
    rebuild_id = start_build("owner_prog", owner_src, "native", owner)
    rebuild = wait_build(rebuild_id)
    print(f"TIME native_rebuild_secs={time.time() - started:.1f}")
    check("rebuild_same_uuid_succeeds", rebuild.get("status") == "success", rebuild.get("stderr") or "")

    reader = str(uuid.uuid4())
    reader_src = (
        NATIVE_LIB
        + f'\nconst LEAK: &str = include_str!("/app/programs/{owner}/src/lib.rs");\n'
        + "const _: &str = LEAK;\n"
    )
    reader_id = start_build("reader_prog", reader_src, "native", reader)
    reader_result = wait_build(reader_id)
    reader_log = reader_result.get("stderr") or ""
    check(
        "cannot_read_other_project_by_absolute_path",
        reader_result.get("status") == "failed" and marker not in reader_log,
        reader_log[-2000:],
    )

    lister = str(uuid.uuid4())
    list_src = NATIVE_LIB + '\nconst LIST: &str = include_str!("/app/programs");\nconst _: &str = LIST;\n'
    list_id = start_build("list_prog", list_src, "native", lister)
    list_result = wait_build(list_id)
    list_log = list_result.get("stderr") or ""
    check(
        "programs_directory_is_not_embedded",
        owner not in list_log and marker not in list_log,
        list_log[-1000:],
    )

    proc_id = str(uuid.uuid4())
    canary = os.environ.get("ISOLATION_CANARY", "")
    proc_src = NATIVE_LIB + '\nconst ENVIRON: &[u8] = include_bytes!("/proc/1/environ");\nconst _: &[u8] = ENVIRON;\n'
    proc_build = start_build("proc_prog", proc_src, "native", proc_id)
    proc_result = wait_build(proc_build)
    proc_log = proc_result.get("stderr") or ""
    leaked = bool(canary) and canary in proc_log
    check(
        "cannot_read_server_environment_through_proc",
        proc_result.get("status") == "failed" and not leaked,
        proc_log[-2000:],
    )

    uid_id = str(uuid.uuid4())
    uid_src = NATIVE_LIB + '\nconst STATUS: &str = include_str!("/proc/self/status");\nconst _: &str = STATUS;\n'
    uid_build = start_build("uid_prog", uid_src, "native", uid_id)
    uid_result = wait_build(uid_build)
    check("status_read_build_succeeds", uid_result.get("status") == "success", uid_result.get("stderr") or "")
    uid_deploy_status, _uid_deploy = request("GET", f"/deploy/{uid_id}/uid_prog")
    check("status_binary_downloaded", uid_deploy_status == 200, str(uid_deploy_status))

    sat_id = str(uuid.uuid4())
    started = time.time()
    sat_build = start_build("counter", SATELLITE_LIB, "satellite", sat_id)
    sat_result = wait_build(sat_build)
    print(f"TIME satellite_build_secs={time.time() - started:.1f}")
    check("satellite_build_succeeds", sat_result.get("status") == "success", sat_result.get("stderr") or "")
    idl = sat_result.get("idl_json")
    check("idl_generation_succeeds", isinstance(idl, str) and "initialize" in idl, str(idl)[:500])

    # Concurrent builds must not observe each other.
    left = str(uuid.uuid4())
    right = str(uuid.uuid4())
    left_marker = f"left-{uuid.uuid4()}"
    right_marker = f"right-{uuid.uuid4()}"
    start_build("left_prog", NATIVE_LIB + f"\n// {left_marker}\n", "native", left)
    start_build(
        "right_prog",
        NATIVE_LIB + f'\nconst OTHER: &str = include_str!("/app/programs/{left}/src/lib.rs");\nconst _: &str = OTHER;\n',
        "native",
        right,
    )
    left_result = wait_build(left)
    right_result = wait_build(right)
    check("concurrent_owner_build_succeeds", left_result.get("status") == "success", left_result.get("stderr") or "")
    right_log = right_result.get("stderr") or ""
    check(
        "concurrent_build_cannot_read_peer_source",
        right_result.get("status") == "failed" and left_marker not in right_log,
        right_log[-2000:],
    )

    container = os.environ.get("CONTAINER")
    if container:
        import subprocess

        project = f"/app/programs/{owner}"
        listed = subprocess.run(
            [
                "docker",
                "exec",
                container,
                "arch-sandbox-run",
                "20001",
                project,
                "/bin/ls",
                "/app/programs",
            ],
            capture_output=True,
            text=True,
        )
        listing = (listed.stdout or "") + (listed.stderr or "")
        check(
            "cannot_list_programs_directory",
            listed.returncode != 0 and owner not in listing,
            listing[-1000:],
        )
        proc = subprocess.run(
            [
                "docker",
                "exec",
                container,
                "arch-sandbox-run",
                "20001",
                project,
                "/bin/cat",
                "/proc/1/environ",
            ],
            capture_output=True,
        )
        proc_out = proc.stdout + proc.stderr
        check(
            "sandbox_cannot_read_pid1_environ",
            proc.returncode != 0 and (not canary or canary.encode() not in proc_out),
            proc_out[-500:].decode("latin1", errors="ignore"),
        )
        uid_run = subprocess.run(
            [
                "docker",
                "exec",
                container,
                "arch-sandbox-run",
                "20001",
                project,
                "/usr/bin/id",
                "-u",
            ],
            capture_output=True,
            text=True,
        )
        check(
            "sandbox_helper_is_not_root",
            uid_run.returncode == 0 and uid_run.stdout.strip() == "20001",
            uid_run.stdout + uid_run.stderr,
        )

    print("ALL CHECKS PASSED")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        print(f"FAIL {exc}")
        sys.exit(1)
