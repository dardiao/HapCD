#!/usr/bin/env python3
"""Structural check for hapcd.iss: referenced stage files exist in repo layout,
version define present, per-user install, no MsgBox (AGENTS gate)."""
import pathlib, re, sys
root = pathlib.Path(__file__).resolve().parents[2]
iss = (root / "packaging/windows/hapcd.iss").read_text(encoding="utf-8")
errs = []
for needle in ["MyAppVersion", "PrivilegesRequired=lowest", "{localappdata}",
               "Hap Series Inc.", "CloseApplications=yes", "desktopicon"]:
    if needle not in iss: errs.append(f"missing: {needle}")
if re.search(r"\bMsgBox\b", iss): errs.append("MsgBox forbidden, use SuppressibleMsgBox")
# stage sources must map to repo files CI stages
stage_map = {"stage\\hapcd.exe": None, "stage\\extension\\*": "extension/manifest.json",
             "stage\\icon.ico": "assets/icon.ico", "stage\\icon.png": "assets/icon.png",
             "stage\\README.md": "README.md"}
for src, repo in stage_map.items():
    if src not in iss: errs.append(f"iss missing source {src}")
    if repo and not (root / repo).exists(): errs.append(f"repo file missing {repo}")
ver = re.search(r'#define MyAppVersion "([\d.]+)"', iss)
cargo = re.search(r'^version = "([\d.]+)"', (root/"Cargo.toml").read_text(encoding="utf-8"), re.M)
if not ver or not cargo or ver.group(1) != cargo.group(1):
    errs.append(f"iss default version {ver and ver.group(1)} != Cargo {cargo and cargo.group(1)}")
print("\n".join(errs) if errs else "iss check OK")
sys.exit(1 if errs else 0)
