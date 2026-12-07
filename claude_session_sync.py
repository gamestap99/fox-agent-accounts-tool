#!/usr/bin/env python3
"""Chuyển lịch sử phiên Claude Code (tab Code của app desktop) giữa các account.

App lưu mỗi phiên là một file metadata:
    ~/Library/Application Support/Claude/claude-code-sessions/<accountId>/<orgId>/local_<id>.json
Nội dung hội thoại nằm ở ~/.claude/projects/<cwd>/<cliSessionId>.jsonl, dùng chung mọi account,
nên chỉ cần chép file metadata sang thư mục của account mới là phiên hiện ra và resume được.

Chạy:  python3 claude_session_sync.py          (mở giao diện trên trình duyệt)
       python3 claude_session_sync.py --list   (liệt kê account)
       python3 claude_session_sync.py copy|sync SRC DST [--apply]   (dòng lệnh, mặc định chỉ xem trước)
       python3 claude_session_sync.py --import-cli DST [--apply]    (nhập phiên CLI/IDE vào một account)
       python3 claude_session_sync.py --antigravity-status
       python3 claude_session_sync.py --antigravity-backup [--apply]
       python3 claude_session_sync.py --antigravity-restore ARCHIVE [--apply]

Script này chỉ xử lý file phiên; app Rust session-sync/ mới là bản đầy đủ (kèm tác vụ hẹn giờ, backlog, sidebar, preset).
"""
import json
import os
import shutil
import socket
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import webbrowser
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

ROOT = Path.home() / "Library/Application Support/Claude/claude-code-sessions"
BACKUP_DIR = Path.home() / ".claude-session-sync-backups"

# Trường gắn với account / org cũ: mang sang account mới thì vô nghĩa hoặc gây lỗi.
ACCOUNT_BOUND = {
    "bridgeSessionIds", "remoteControlAutoEligible", "remoteControlUserEnabled",
    "sendToProjectRemoteControlOffer", "startedFromEnvironmentId", "envScopeId",
    "scheduledTaskId", "connectorKeyHolders", "remoteMcpServersConfig",
    "error", "errorAt", "errorCategory", "errorRows", "priorErrorMark",
}


# ---------- dữ liệu ----------

def accounts():
    out = []
    if not ROOT.exists():
        return out
    for org in sorted(ROOT.glob("*/*")):
        if not org.is_dir():
            continue
        files = list(org.glob("local_*.json"))
        newest = max((f.stat().st_mtime for f in files), default=0)
        titles = []
        for f in sorted(files, key=lambda p: p.stat().st_mtime, reverse=True)[:3]:
            try:
                titles.append(json.loads(f.read_text()).get("title", ""))
            except Exception:
                pass
        out.append({
            "id": f"{org.parent.name}/{org.name}",
            "count": len(files),
            "newest": time.strftime("%Y-%m-%d %H:%M", time.localtime(newest)) if newest else "—",
            "newestTs": newest,
            "sample": titles,
        })
    out.sort(key=lambda a: a["newestTs"], reverse=True)
    return out


def load_dir(d: Path):
    sessions = {}
    for f in d.glob("local_*.json"):
        try:
            sessions[f.name] = json.loads(f.read_text())
        except Exception:
            pass
    deleted = {p.name[len("deleted_"):] for p in d.glob("deleted_*")}
    return sessions, deleted


def is_deleted(fname, deleted):
    # file: local_<uuid>.json, marker: deleted_<uuid>
    return fname[len("local_"):-len(".json")] in deleted


def stamp(s):
    return max(s.get("lastActivityAt") or 0, s.get("lastFocusedAt") or 0, s.get("createdAt") or 0)


def clean(s):
    return {k: v for k, v in s.items() if k not in ACCOUNT_BOUND}


def plan(src_id, dst_id, mode):
    src, dst = ROOT / src_id, ROOT / dst_id
    if src == dst:
        raise ValueError("Nguồn và đích trùng nhau.")
    for d in (src, dst):
        if not d.is_dir():
            raise ValueError(f"Không thấy thư mục account {d.relative_to(ROOT)}")
    s_sess, s_del = load_dir(src)
    d_sess, d_del = load_dir(dst)
    ops = []  # (thư mục đích, tên file, dữ liệu, loại)
    for name, s in s_sess.items():
        if is_deleted(name, d_del):
            continue
        if name not in d_sess:
            ops.append((dst, name, clean(s), "new→" + "dst"))
        elif mode == "sync" and stamp(s) > stamp(d_sess[name]):
            ops.append((dst, name, {**d_sess[name], **clean(s)}, "upd→dst"))
    if mode == "sync":
        for name, s in d_sess.items():
            if is_deleted(name, s_del):
                continue
            if name not in s_sess:
                ops.append((src, name, clean(s), "new→src"))
            elif stamp(s) > stamp(s_sess[name]):
                ops.append((src, name, {**s_sess[name], **clean(s)}, "upd→src"))
    return src, dst, ops


def summary(ops):
    c = {}
    for *_, kind in ops:
        c[kind] = c.get(kind, 0) + 1
    return c


def app_running():
    try:
        return subprocess.run(["pgrep", "-x", "Claude"], capture_output=True).returncode == 0
    except Exception:
        return False


def backup(dirs):
    BACKUP_DIR.mkdir(exist_ok=True)
    path = BACKUP_DIR / f"sessions-{time.strftime('%Y%m%d-%H%M%S')}.tar.gz"
    with tarfile.open(path, "w:gz") as t:
        for d in dirs:
            t.add(d, arcname=str(d.relative_to(ROOT)))
    return path


def merge_archived(d: Path, names):
    idx = d / "archived-sessions.idx"
    try:
        data = json.loads(idx.read_text())
    except Exception:
        data = {"v": 1, "archived": []}
    have = set(data.get("archived", []))
    data["archived"] = sorted(have | names)
    tmp = idx.with_suffix(".idx.tmp")
    tmp.write_text(json.dumps(data, separators=(",", ":")))
    tmp.replace(idx)


def apply(src_id, dst_id, mode):
    src, dst, ops = plan(src_id, dst_id, mode)
    if not ops:
        return {"changed": 0, "summary": {}, "backup": None}
    bk = backup({src, dst} if mode == "sync" else {dst})
    archived = {}
    for d, name, data, _ in ops:
        tmp = d / (name + ".tmp")
        tmp.write_text(json.dumps(data, ensure_ascii=False))
        tmp.replace(d / name)
        if data.get("isArchived"):
            archived.setdefault(d, set()).add(data.get("sessionId") or name[:-5])
    for d, names in archived.items():
        merge_archived(d, names)
    return {"changed": len(ops), "summary": summary(ops), "backup": str(bk)}


# ---------- phiên CLI / IDE ----------
# CLI và IDE (VS Code, JetBrains…) chạy chung một bản `claude` nên hội thoại nằm ở
# ~/.claude/projects/<slug-cwd>/<uuid>.jsonl, dùng chung mọi account. Tab Code của App
# chỉ hiện phiên có file metadata local_<uuid>.json trong thư mục account, nên phiên tạo
# từ CLI/IDE không tự xuất hiện. Phần này nhập chúng vào một account.

CLI_PROJECTS = Path.home() / ".claude/projects"


def _window(p, from_end, n):
    with open(p, "rb") as f:
        f.seek(0, 2)
        size = f.tell()
        if from_end:
            f.seek(max(0, size - n))
        return f.read(n).decode("utf-8", "replace")


def _iso_ms(s):
    try:
        from datetime import datetime

        return int(datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp() * 1000)
    except Exception:
        return None


def _strip_tags(s):
    out, depth = [], 0
    for c in s:
        if c == "<":
            depth += 1
        elif c == ">" and depth:
            depth -= 1
        elif not depth:
            out.append(c)
    return " ".join("".join(out).split())


def _truncate(s, n=80):
    s = s.strip()
    return s if len(s) <= n else s[: n - 1] + "…"


def _user_text(d):
    c = (d.get("message") or {}).get("content")
    if isinstance(c, str):
        return c
    if isinstance(c, list):
        parts = [b.get("text", "") for b in c if isinstance(b, dict) and b.get("text")]
        return " ".join(parts) if parts else None
    return None


def _scan(text, st):
    for line in text.splitlines():
        try:
            d = json.loads(line)
        except Exception:
            continue
        ts = _iso_ms(d["timestamp"]) if isinstance(d.get("timestamp"), str) else None
        if ts is not None:
            st["first"] = ts if st["first"] is None else min(st["first"], ts)
            st["last"] = ts if st["last"] is None else max(st["last"], ts)
        if d.get("cwd"):
            st["cwd"] = d["cwd"]
        if d.get("type") == "custom-title" and (d.get("customTitle") or "").strip():
            st["title"] = d["customTitle"].strip()
        elif d.get("type") == "user" and st["first_user"] is None:
            t = _strip_tags(_user_text(d) or "")
            if t:
                st["first_user"] = t


def cli_sessions():
    out = []
    if not CLI_PROJECTS.is_dir():
        return out
    for p in CLI_PROJECTS.glob("*/*.jsonl"):
        st = {"first": None, "last": None, "cwd": None, "title": None, "first_user": None}
        try:
            _scan(_window(p, False, 64 * 1024), st)
            _scan(_window(p, True, 128 * 1024), st)
        except Exception:
            continue
        if not st["cwd"]:
            continue
        mtime = int(p.stat().st_mtime * 1000)
        created = st["first"] or mtime
        last = max(st["last"] or mtime, created)
        title = st["title"] or st["first_user"] or f"Phiên {p.stem[:8]}"
        out.append({"id": p.stem, "cwd": st["cwd"], "title": _truncate(title), "created": created, "last": last})
    out.sort(key=lambda s: s["last"], reverse=True)
    return out


def import_plan(account_id):
    d = ROOT / account_id
    if not d.is_dir():
        raise ValueError(f"Không thấy thư mục account {account_id}")
    have = set()
    for f in d.glob("local_*.json"):
        try:
            s = json.loads(f.read_text())
            have.add(s.get("cliSessionId") or f.name[len("local_"):-len(".json")])
        except Exception:
            have.add(f.name[len("local_"):-len(".json")])
    deleted = {p.name[len("deleted_"):] for p in d.glob("deleted_*")}
    sessions = [s for s in cli_sessions() if s["id"] not in have and s["id"] not in deleted]
    return sessions, len(have)


def import_apply(account_id):
    sessions, _ = import_plan(account_id)
    if not sessions:
        return {"count": 0, "backup": None}
    d = ROOT / account_id
    bk = backup({d})
    for s in sessions:
        meta = {
            "sessionId": f"local_{s['id']}",
            "cliSessionId": s["id"],
            "cwd": s["cwd"],
            "originCwd": s["cwd"],
            "createdAt": s["created"],
            "lastActivityAt": s["last"],
            "isArchived": False,
            "title": s["title"],
            "titleSource": "auto",
            "permissionMode": "default",
            "alwaysAllowedReasons": [],
            "sessionPermissionUpdates": [],
        }
        (d / f"local_{s['id']}.json").write_text(json.dumps(meta, ensure_ascii=False))
    return {"count": len(sessions), "backup": str(bk)}


AG_ROOT = Path.home() / ".gemini/antigravity"
AG_BACKUP_DIR = Path.home() / ".antigravity-session-backups"
AG_WHITELIST = (
    "conversations",
    "brain",
    "annotations",
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "conversation_summaries.db-shm",
    "agyhub_summaries_proto.pb",
    "antigravity_state.pbtxt",
)
AG_APP_OPEN = "App Antigravity đang mở. Thoát hẳn app (⌘Q) rồi thử lại."


def antigravity_listed(ps_output: str) -> bool:
    if not ps_output.strip():
        raise RuntimeError("Lệnh ps kiểm tra app Antigravity không trả về dòng nào, coi như app đang mở.")
    for line in ps_output.splitlines():
        t = line.strip()
        if t == "Antigravity" or t.endswith("/Antigravity") or "/Antigravity.app/" in t:
            return True
    return False


def antigravity_app_running() -> bool:
    try:
        out = subprocess.run(["/bin/ps", "-Ao", "comm="], capture_output=True, text=True)
        if out.returncode != 0:
            return True
        return antigravity_listed(out.stdout)
    except Exception:
        return True


def _ag_present(root: Path):
    return [name for name in AG_WHITELIST if (root / name).exists() or (root / name).is_symlink()]


def _ag_tree_size(path: Path) -> int:
    try:
        st = path.lstat()
    except OSError:
        return 0
    if path.is_symlink():
        return 0
    if not path.is_dir():
        return st.st_size
    total = 0
    for cur, _, files in os.walk(path, followlinks=False):
        for fname in files:
            p = Path(cur) / fname
            if not p.is_symlink():
                try:
                    total += p.lstat().st_size
                except OSError:
                    pass
    return total


def _fmt_bytes(n: int) -> str:
    for unit in ("B", "KB", "MB", "GB"):
        if n < 1024 or unit == "GB":
            return f"{n} B" if unit == "B" else f"{n:.1f} {unit}"
        n /= 1024.0
    return f"{n} B"


def _ag_safe_iterdir(path: Path):
    try:
        return list(path.iterdir()) if path.is_dir() else []
    except OSError:
        return []


def antigravity_status(root=None):
    root = Path(root) if root is not None else AG_ROOT
    exists = root.is_dir()
    if not exists:
        return {
            "exists": False,
            "root": str(root),
            "sessions": 0,
            "brainDirs": 0,
            "annotations": 0,
            "totalBytes": 0,
            "totalSize": "0 B",
            "present": [],
        }
    present = _ag_present(root)
    stems = set()
    for p in _ag_safe_iterdir(root / "conversations"):
        if p.name.endswith(".db") or p.name.endswith(".pb"):
            stems.add(p.name[:-3])
    brain_dirs = sum(1 for p in _ag_safe_iterdir(root / "brain") if p.is_dir())
    annotations = sum(1 for p in _ag_safe_iterdir(root / "annotations") if p.is_file())
    total = sum(_ag_tree_size(root / name) for name in present)
    return {
        "exists": True,
        "root": str(root),
        "sessions": len(stems),
        "brainDirs": brain_dirs,
        "annotations": annotations,
        "totalBytes": total,
        "totalSize": _fmt_bytes(total),
        "present": present,
    }


def antigravity_backups(backup_dir=None):
    bdir = Path(backup_dir) if backup_dir is not None else AG_BACKUP_DIR
    if not bdir.is_dir():
        return []
    out = []
    for p in bdir.iterdir():
        if not p.is_file():
            continue
        if not (p.name.startswith("antigravity-") and p.name.endswith(".tar.gz")):
            continue
        st = p.stat()
        out.append({
            "name": p.name,
            "path": str(p),
            "size": st.st_size,
            "sizeText": _fmt_bytes(st.st_size),
            "modified": time.strftime("%Y-%m-%d %H:%M", time.localtime(st.st_mtime)),
            "mtime": st.st_mtime,
        })
    out.sort(key=lambda x: (x["mtime"], x["name"]), reverse=True)
    return out


def _ag_next_archive(bdir: Path, prefix: str) -> Path:
    ts = time.strftime("%Y%m%d-%H%M%S")
    cand = bdir / f"{prefix}-{ts}.tar.gz"
    if not cand.exists() and not cand.is_symlink():
        return cand
    n = 1
    while True:
        cand = bdir / f"{prefix}-{ts}-{n}.tar.gz"
        if not cand.exists() and not cand.is_symlink():
            return cand
        n += 1


def _ag_create_archive(root: Path, items, bdir: Path, prefix: str, check_running: bool):
    if check_running and antigravity_app_running():
        raise ValueError(AG_APP_OPEN)
    existed = bdir.exists()
    bdir.mkdir(mode=0o700, parents=True, exist_ok=True)
    if not existed:
        os.chmod(bdir, 0o700)
    final_path = _ag_next_archive(bdir, prefix)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{prefix}-", suffix=".tar.gz.tmp", dir=str(bdir))
    os.close(fd)
    tmp_path = Path(tmp_name)
    try:
        os.chmod(tmp_path, 0o600)
        with tarfile.open(tmp_path, "w:gz") as tf:
            for item in items:
                tf.add(root / item, arcname=item)
        os.chmod(tmp_path, 0o600)
        if check_running and antigravity_app_running():
            raise ValueError(AG_APP_OPEN)
        size = tmp_path.stat().st_size
        tmp_path.replace(final_path)
        return final_path, size
    except Exception:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def antigravity_backup(root=None, backup_dir=None, check_running=True):
    root = Path(root) if root is not None else AG_ROOT
    bdir = Path(backup_dir) if backup_dir is not None else AG_BACKUP_DIR
    if check_running and antigravity_app_running():
        raise ValueError(AG_APP_OPEN)
    items = _ag_present(root)
    if not items:
        raise ValueError(f"Không có dữ liệu phiên Antigravity nào trong {root}.")
    archive, size = _ag_create_archive(root, items, bdir, "antigravity", check_running)
    return {
        "archive": str(archive),
        "items": items,
        "size": size,
        "sizeText": _fmt_bytes(size),
    }


def _ag_resolve_backup_in_dir(name_or_path, backup_dir=None) -> Path:
    if not isinstance(name_or_path, str) or not name_or_path:
        raise ValueError("Thiếu tên file sao lưu.")
    if (
        "/" in name_or_path
        or "\\" in name_or_path
        or "\x00" in name_or_path
        or name_or_path in (".", "..")
        or Path(name_or_path).name != name_or_path
    ):
        raise ValueError("Tên file sao lưu không hợp lệ.")
    bdir = Path(backup_dir) if backup_dir is not None else AG_BACKUP_DIR
    cand = bdir / name_or_path
    try:
        st = cand.lstat()
    except OSError:
        raise ValueError(f"Không tìm thấy file sao lưu {name_or_path}.")
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        raise ValueError("File sao lưu không hợp lệ.")
    bdir_resolved = bdir.resolve()
    cand_resolved = cand.resolve()
    if cand_resolved.parent != bdir_resolved:
        raise ValueError("File sao lưu nằm ngoài thư mục cho phép.")
    return cand_resolved


def _ag_validate_member(member: tarfile.TarInfo):
    raw = member.name.strip()
    if not raw:
        return None
    if raw.startswith("/") or raw.startswith("\\"):
        raise ValueError(f"Archive chứa đường dẫn tuyệt đối không hợp lệ: {raw}")
    trimmed = raw
    while trimmed.startswith("./"):
        trimmed = trimmed[2:]
    if not trimmed or trimmed == ".":
        if not member.isdir():
            raise ValueError(f"Archive chứa mục không hợp lệ: {raw}")
        return None
    parts = [p for p in trimmed.split("/") if p]
    if any(p == ".." for p in parts):
        raise ValueError(f"Archive chứa đường dẫn không an toàn: {raw}")
    top = parts[0]
    if top not in AG_WHITELIST:
        raise ValueError(f"Archive chứa mục ngoài danh sách cho phép: {raw}")
    if member.issym():
        raise ValueError(f"Archive chứa symlink không được phép: {raw}")
    if member.islnk():
        raise ValueError(f"Archive chứa hardlink không được phép: {raw}")
    if not (member.isreg() or member.isdir()):
        raise ValueError(f"Archive chứa mục đặc biệt không được phép: {raw}")
    return top


def antigravity_restore_plan(archive, root=None):
    arch = Path(archive)
    if not arch.is_file():
        raise ValueError(f"Không tìm thấy file sao lưu {arch}.")
    found = set()
    file_count = 0
    try:
        with tarfile.open(arch, "r:gz") as tf:
            for m in tf.getmembers():
                top = _ag_validate_member(m)
                if top is not None:
                    found.add(top)
                    if not m.isdir():
                        file_count += 1
    except ValueError:
        raise
    except Exception as e:
        raise ValueError(f"Không đọc được archive {arch}: {e}")
    if not found:
        raise ValueError("Archive không chứa dữ liệu phiên Antigravity nào.")
    items = [w for w in AG_WHITELIST if w in found]
    return {
        "archive": str(arch),
        "items": items,
        "fileCount": file_count,
    }


def _ag_validate_extracted(staging: Path):
    for child in staging.iterdir():
        if child.name not in AG_WHITELIST:
            raise ValueError(f"Archive chứa mục ngoài danh sách cho phép: {child.name}")
    for cur, dirs, files in os.walk(staging, followlinks=False):
        for name in dirs + files:
            p = Path(cur) / name
            st = p.lstat()
            if stat.S_ISLNK(st.st_mode):
                raise ValueError(f"Archive chứa symlink không được phép: {p}")
            if stat.S_ISREG(st.st_mode):
                if st.st_nlink != 1:
                    raise ValueError(f"Archive chứa hardlink không được phép: {p}")
            elif not stat.S_ISDIR(st.st_mode):
                raise ValueError(f"Archive chứa mục đặc biệt không được phép: {p}")


def _ag_rollback_swap(swapped, moved_old):
    errs = []
    for dst, src in reversed(swapped):
        try:
            os.rename(dst, src)
        except OSError as e:
            errs.append(f"{dst}: {e}")
    for old_slot, dst in reversed(moved_old):
        try:
            os.rename(old_slot, dst)
        except OSError as e:
            errs.append(f"{dst}: {e}")
    return errs


def _ag_swap_from_staging(staging: Path, root: Path, items, pre_backup):
    install_items = [
        item for item in items
        if (staging / item).exists() or (staging / item).is_symlink()
    ]
    old_names = []
    if "conversation_summaries.db" in items:
        for sidecar in ("conversation_summaries.db-wal", "conversation_summaries.db-shm"):
            sp = root / sidecar
            if sidecar not in items and (sp.exists() or sp.is_symlink()):
                old_names.append(sidecar)
    for item in install_items:
        dst = root / item
        if dst.exists() or dst.is_symlink():
            old_names.append(item)

    moved_old = []
    swapped = []
    failed_target = None
    try:
        for name in old_names:
            dst = root / name
            old_slot = staging / f".old-{name}"
            failed_target = dst
            os.rename(dst, old_slot)
            moved_old.append((old_slot, dst))
        for item in install_items:
            src = staging / item
            dst = root / item
            failed_target = dst
            os.rename(src, dst)
            swapped.append((dst, src))
    except OSError as e:
        rb_errs = _ag_rollback_swap(swapped, moved_old)
        if not rb_errs:
            raise ValueError(
                f"Khôi phục thất bại tại {failed_target} ({e}); đã hoàn tác về trạng thái cũ."
            ) from e
        joined = "; ".join(rb_errs)
        if pre_backup:
            raise ValueError(
                f"Khôi phục thất bại tại {failed_target} ({e}) và hoàn tác bị lỗi ({joined}). "
                f"Dùng bản dự phòng tại {pre_backup} để khôi phục lại."
            ) from e
        raise ValueError(
            f"Khôi phục thất bại tại {failed_target} ({e}) và hoàn tác bị lỗi ({joined})."
        ) from e


def antigravity_restore_apply(archive, root=None, backup_dir=None, check_running=True):
    root = Path(root) if root is not None else AG_ROOT
    bdir = Path(backup_dir) if backup_dir is not None else AG_BACKUP_DIR
    if check_running and antigravity_app_running():
        raise ValueError(AG_APP_OPEN)
    p = antigravity_restore_plan(archive, root)
    existing = _ag_present(root)
    pre_backup = None
    if existing:
        pre_path, _ = _ag_create_archive(root, existing, bdir, "antigravity-pre-restore", check_running)
        pre_backup = str(pre_path)

    parent = root.parent if root.parent else root
    parent_existed = parent.exists()
    parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    if not parent_existed:
        os.chmod(parent, 0o700)
    staging = Path(tempfile.mkdtemp(prefix=".antigravity-restore-", dir=str(parent)))
    os.chmod(staging, 0o700)
    try:
        with tarfile.open(archive, "r:gz") as tf:
            members = tf.getmembers()
            for m in members:
                _ag_validate_member(m)
            tf.extractall(staging, members=members)
        _ag_validate_extracted(staging)
        if check_running and antigravity_app_running():
            raise ValueError(AG_APP_OPEN)
        root_existed = root.exists()
        root.mkdir(mode=0o700, parents=True, exist_ok=True)
        if not root_existed:
            os.chmod(root, 0o700)
        _ag_swap_from_staging(staging, root, p["items"], pre_backup)
    finally:
        shutil.rmtree(staging, ignore_errors=True)
    return {
        "items": p["items"],
        "preBackup": pre_backup,
    }


# ---------- giao diện web ----------

PAGE = """<!doctype html><html lang="vi"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>fox-accounts-tool</title>
<style>
:root{--bg:#f5f5f7;--card:#fff;--fg:#1d1d1f;--mut:#6e6e73;--line:#d2d2d7;--acc:#0071e3;--warn:#b25000}
@media(prefers-color-scheme:dark){:root{--bg:#000;--card:#1c1c1e;--fg:#f5f5f7;--mut:#98989d;--line:#38383a;--acc:#0a84ff;--warn:#ff9f0a}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--fg);font:15px -apple-system,system-ui,sans-serif}
main{max-width:640px;margin:40px auto;padding:0 16px}h1{font-size:28px;margin:0 0 4px}p.sub{color:var(--mut);margin:0 0 24px}
.card{background:var(--card);border-radius:14px;padding:20px;margin-bottom:16px}
label{display:block;font-size:13px;color:var(--mut);margin:0 0 6px}select{width:100%;font:inherit;padding:10px;border-radius:10px;border:1px solid var(--line);background:var(--card);color:var(--fg)}
.meta{font-size:13px;color:var(--mut);margin:6px 0 16px;min-height:18px}
.row{display:flex;gap:12px}button{flex:1;font:600 15px inherit;font-family:inherit;padding:14px;border-radius:12px;border:0;cursor:pointer}
#copy{background:var(--acc);color:#fff}#sync{background:transparent;color:var(--acc);border:1.5px solid var(--acc)}
#import{width:100%;margin-top:10px;background:transparent;color:var(--fg);border:1.5px solid var(--line)}
button:disabled{opacity:.4;cursor:default}.hint{font-size:13px;color:var(--mut);margin-top:12px;line-height:1.5}
#out{white-space:pre-wrap;font:13px ui-monospace,Menlo,monospace}.warn{color:var(--warn);font-weight:600}
</style></head><body><main>
<h1>fox-accounts-tool</h1><p class="sub">Chuyển lịch sử phiên tab Code sang account khác.</p>
<div class="card" id="appwarn" hidden><span class="warn">App Claude đang mở.</span> Thoát hẳn app (⌘Q) trước khi chạy, nếu không app có thể ghi đè lại.</div>
<div class="card">
<label>Từ account</label><select id="src"></select><div class="meta" id="srcm"></div>
<label>Sang account</label><select id="dst"></select><div class="meta" id="dstm"></div>
<div class="row"><button id="copy">Sao chép</button><button id="sync">Đồng bộ</button></div>
<button id="import">Nhập phiên CLI/IDE vào account đích</button>
<div class="hint"><b>Sao chép</b>: phiên nào account đích chưa có thì chép sang, không đụng phiên đã có.<br>
<b>Đồng bộ</b>: hai chiều, phiên thiếu bên nào thì chép sang bên đó, phiên có cả hai bên thì lấy bản mới hơn.<br>
<b>Nhập phiên CLI/IDE</b>: lấy phiên tạo bằng <code>claude</code> trong terminal hoặc IDE (ở ~/.claude/projects) chưa có trong account đích, thêm vào tab Code.<br>
Trước khi ghi, tool tự nén bản sao lưu vào ~/.claude-session-sync-backups.</div>
</div>
<div class="card" id="res" hidden><div id="out"></div></div>
<div class="card">
<h2 style="font-size:19px;margin:0 0 8px">Antigravity (Sao lưu / Khôi phục)</h2>
<div id="agwarn" class="meta" hidden><span class="warn">App Antigravity đang mở.</span> Thoát hẳn app (⌘Q) trước khi sao lưu hoặc khôi phục.</div>
<div class="meta" id="agmeta">Đang kiểm tra…</div>
<button id="agbackup" style="width:100%;background:var(--acc);color:#fff;margin-bottom:12px">Sao lưu dữ liệu Antigravity</button>
<label>Bản sao lưu đã có</label><select id="aglist"></select>
<button id="agrestore" style="width:100%;margin-top:10px;background:transparent;color:var(--fg);border:1.5px solid var(--line)">Khôi phục bản đã chọn</button>
<div class="hint">Chỉ sao lưu lịch sử phiên (conversations, brain, annotations, summaries, state), không đụng đăng nhập hay token.<br>
Khi khôi phục, tool tự sao lưu dữ liệu hiện tại trước khi ghi đè. Bản sao lưu nằm tại ~/.antigravity-session-backups.</div>
</div>
</main><script>
let accs=[];const $=id=>document.getElementById(id);
function meta(id){const a=accs.find(x=>x.id===id);return a?`${a.count} phiên · mới nhất ${a.newest}${a.sample.length?' · "'+a.sample.filter(Boolean).slice(0,2).join('", "')+'"':''}`:''}
function refreshMeta(){$('srcm').textContent=meta($('src').value);$('dstm').textContent=meta($('dst').value)}
async function load(){const r=await (await fetch('/api/state')).json();accs=r.accounts;$('appwarn').hidden=!r.appRunning;
 for(const s of ['src','dst']){const v=$(s).value;$(s).innerHTML=accs.map(a=>`<option value="${a.id}">${a.id.slice(0,8)}… / ${a.id.split('/')[1].slice(0,8)}… (${a.count} phiên)</option>`).join('');if(v)$(s).value=v}
 if(!$('dst').dataset.init&&accs.length>1){$('src').value=accs[0].id;$('dst').value=accs[1].id;$('dst').dataset.init=1}refreshMeta()}
const names={'new→dst':'chép mới sang đích','upd→dst':'cập nhật ở đích','new→src':'chép mới về nguồn','upd→src':'cập nhật ở nguồn'};
async function run(mode){const src=$('src').value,dst=$('dst').value;if(src===dst){alert('Chọn hai account khác nhau.');return}
 const q=JSON.stringify({src,dst,mode});const p=await (await fetch('/api/plan',{method:'POST',body:q})).json();
 if(p.error){show(p.error);return}const lines=Object.entries(p.summary).map(([k,v])=>`  ${v} phiên ${names[k]}`);
 if(!lines.length){show('Không có gì cần làm, hai bên đã khớp.');return}
 if(!confirm(`${mode==='copy'?'Sao chép':'Đồng bộ'}:\\n${lines.join('\\n')}\\n\\nTiếp tục?`))return;
 const r=await (await fetch('/api/apply',{method:'POST',body:q})).json();
 show(r.error||`Xong: ${r.changed} phiên.\\n${Object.entries(r.summary).map(([k,v])=>`  ${v} ${names[k]}`).join('\\n')}\\nSao lưu: ${r.backup}\\n\\nMở lại app Claude, đăng nhập account đích để thấy phiên.`);load()}
function show(t){$('res').hidden=false;$('out').textContent=t}
async function runImport(){const dst=$('dst').value;
 const p=await (await fetch('/api/import-plan',{method:'POST',body:JSON.stringify({dst})})).json();
 if(p.error){show(p.error);return}
 if(!p.sessions){show('Không có phiên CLI/IDE nào cần nhập, account đích đã có đủ.');return}
 if(!confirm(`Nhập ${p.sessions} phiên CLI/IDE vào account đích?`))return;
 const r=await (await fetch('/api/import-apply',{method:'POST',body:JSON.stringify({dst})})).json();
 show(r.error||`Xong: nhập ${r.count} phiên CLI/IDE.\\nSao lưu: ${r.backup}\\n\\nMở lại app Claude, đăng nhập account đích để thấy phiên.`);load()}
$('src').onchange=$('dst').onchange=refreshMeta;$('copy').onclick=()=>run('copy');$('sync').onclick=()=>run('sync');$('import').onclick=runImport;
async function loadAg(){const r=await (await fetch('/api/ag/state')).json();$('agwarn').hidden=!r.appRunning;
 const s=r.status;$('agmeta').textContent=s.exists&&s.present.length?`${s.sessions} phiên · ${s.brainDirs} thư mục brain · ${s.annotations} annotations · ${s.totalSize}`:'Chưa thấy dữ liệu phiên Antigravity trên máy.';
 $('agbackup').disabled=!s.present.length;
 const sel=$('aglist'),prev=sel.value;
 sel.replaceChildren();
 if(r.backups.length){for(const b of r.backups)sel.add(new Option(`${b.name} (${b.modified}, ${b.sizeText})`,b.name))}
 else{sel.add(new Option('Chưa có bản sao lưu nào',''))}
 if(prev&&r.backups.some(b=>b.name===prev))sel.value=prev;
 $('agrestore').disabled=!r.backups.length}
async function runAgBackup(){if(!confirm('Sao lưu dữ liệu phiên Antigravity hiện tại?'))return;
 const r=await (await fetch('/api/ag/backup',{method:'POST',body:'{}'})).json();
 show(r.error||`Xong: đã sao lưu ${r.items.length} mục (${r.sizeText}).\\nFile: ${r.archive}`);loadAg()}
async function runAgRestore(){const archive=$('aglist').value;if(!archive)return;
 const p=await (await fetch('/api/ag/restore-plan',{method:'POST',body:JSON.stringify({archive})})).json();
 if(p.error){show(p.error);return}
 if(!confirm(`Khôi phục ${p.items.length} mục (${p.fileCount} file) từ ${archive}?\\n(Tool sẽ tự sao lưu dữ liệu hiện tại trước khi ghi đè.)`))return;
 const r=await (await fetch('/api/ag/restore-apply',{method:'POST',body:JSON.stringify({archive})})).json();
 show(r.error||`Xong: đã khôi phục ${r.items.length} mục.${r.preBackup?'\\nBản dự phòng: '+r.preBackup:''}\\n\\nMở lại app Antigravity để thấy phiên.`);loadAg()}
$('agbackup').onclick=runAgBackup;$('agrestore').onclick=runAgRestore;
load();loadAg();setInterval(()=>{load();loadAg()},5000);
</script></body></html>"""


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, code, body, ctype="application/json"):
        b = body if isinstance(body, bytes) else json.dumps(body, ensure_ascii=False).encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype + "; charset=utf-8")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        if self.path == "/":
            self.send(200, PAGE.encode(), "text/html")
        elif self.path == "/api/state":
            self.send(200, {"accounts": accounts(), "appRunning": app_running()})
        elif self.path == "/api/ag/state":
            self.send(200, {
                "status": antigravity_status(),
                "backups": antigravity_backups(),
                "appRunning": antigravity_app_running(),
            })
        else:
            self.send(404, {"error": "not found"})

    def do_POST(self):
        # chỉ nhận request từ chính trang này
        if self.headers.get("Origin") not in (None, f"http://127.0.0.1:{self.server.server_port}"):
            return self.send(403, {"error": "forbidden"})
        try:
            q = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
            if self.path in ("/api/plan", "/api/apply"):
                if q.get("mode") not in ("copy", "sync"):
                    raise ValueError("mode sai")
                if self.path == "/api/plan":
                    _, _, ops = plan(q["src"], q["dst"], q["mode"])
                    return self.send(200, {"summary": summary(ops)})
                if app_running():
                    raise ValueError("App Claude đang mở. Thoát hẳn app (⌘Q) rồi bấm lại.")
                return self.send(200, apply(q["src"], q["dst"], q["mode"]))
            if self.path == "/api/import-plan":
                sessions, already = import_plan(q["dst"])
                return self.send(200, {"sessions": len(sessions), "already": already})
            if self.path == "/api/import-apply":
                if app_running():
                    raise ValueError("App Claude đang mở. Thoát hẳn app (⌘Q) rồi bấm lại.")
                return self.send(200, import_apply(q["dst"]))
            if self.path == "/api/ag/backup":
                return self.send(200, antigravity_backup())
            if self.path == "/api/ag/restore-plan":
                arch = _ag_resolve_backup_in_dir(q.get("archive"))
                return self.send(200, antigravity_restore_plan(arch))
            if self.path == "/api/ag/restore-apply":
                arch = _ag_resolve_backup_in_dir(q.get("archive"))
                return self.send(200, antigravity_restore_apply(arch))
            self.send(404, {"error": "not found"})
        except Exception as e:
            self.send(200, {"error": str(e)})


def serve():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    srv = HTTPServer(("127.0.0.1", port), H)
    url = f"http://127.0.0.1:{port}/"
    print(f"fox-accounts-tool đang chạy ở {url}  (Ctrl+C để tắt)")
    threading.Timer(0.5, lambda: webbrowser.open(url)).start()
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


def cli(argv):
    if argv[0] == "--list":
        for a in accounts():
            print(f"{a['id']}  {a['count']:>5} phiên  mới nhất {a['newest']}  {a['sample'][:2]}")
        return
    if argv[0] == "--import-cli":
        account = argv[1]
        sessions, already = import_plan(account)
        print(f"Xem trước: {len(sessions)} phiên CLI/IDE mới ({already} đã có)")
        for s in sessions[:10]:
            print(f"  + {s['id'][:8]} {s['title']}")
        if "--apply" in argv and sessions:
            if app_running():
                sys.exit("App Claude đang mở. Thoát hẳn app (⌘Q) rồi chạy lại.")
            print(import_apply(account))
        return
    if argv[0] == "--antigravity-status":
        if argv[1:]:
            sys.exit("usage: --antigravity-status")
        st = antigravity_status()
        running = "đang mở" if antigravity_app_running() else "đã đóng"
        print(f"root: {st['root']}")
        print(f"app: {running}")
        if not st["exists"]:
            print("status: chưa có thư mục dữ liệu")
            return
        print(f"sessions: {st['sessions']} | brain: {st['brainDirs']} | annotations: {st['annotations']} | size: {st['totalSize']}")
        print("items:", ", ".join(st["present"]) or "—")
        return
    if argv[0] == "--antigravity-backup":
        flags = [x for x in argv[1:] if x.startswith("--")]
        pos = [x for x in argv[1:] if not x.startswith("--")]
        if any(f != "--apply" for f in flags) or pos:
            sys.exit("usage: --antigravity-backup [--apply]")
        st = antigravity_status()
        if not st["present"]:
            sys.exit(f"Không có dữ liệu phiên Antigravity nào trong {st['root']}.")
        print(f"Xem trước: sao lưu {len(st['present'])} mục ({st['totalSize']}, {st['sessions']} phiên) -> {AG_BACKUP_DIR}")
        print("  items:", ", ".join(st["present"]))
        if "--apply" in flags:
            try:
                print(antigravity_backup())
            except ValueError as e:
                sys.exit(str(e))
        return
    if argv[0] == "--antigravity-restore":
        flags = [x for x in argv[1:] if x.startswith("--")]
        pos = [x for x in argv[1:] if not x.startswith("--")]
        if any(f != "--apply" for f in flags) or len(pos) != 1:
            sys.exit("usage: --antigravity-restore <archive> [--apply]")
        arch = pos[0]
        try:
            p = antigravity_restore_plan(arch)
            print(f"Xem trước: khôi phục {len(p['items'])} mục ({p['fileCount']} file) từ {p['archive']} -> {AG_ROOT}")
            print("  items:", ", ".join(p["items"]))
            if "--apply" in flags:
                print(antigravity_restore_apply(arch))
        except ValueError as e:
            sys.exit(str(e))
        return
    mode, src, dst = argv[0], argv[1], argv[2]
    _, _, ops = plan(src, dst, mode)
    print("Xem trước:", summary(ops) or "không có gì cần làm")
    if "--apply" in argv and ops:
        if app_running():
            sys.exit("App Claude đang mở. Thoát hẳn app (⌘Q) rồi chạy lại.")
        print(apply(src, dst, mode))


if __name__ == "__main__":
    cli(sys.argv[1:]) if len(sys.argv) > 1 else serve()
