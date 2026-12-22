#!/usr/bin/env python3
"""Read-only lookup of a 1z conversation stored in sessions.db.

Usage:
    query_session.py <session-id> [options]
    query_session.py --list [N]

The database is opened read-only so querying never changes sessions or interferes with a
running daemon. Session IDs copied from the sidebar context menu (or a unique prefix) are
accepted. The output is a Markdown transcript with user messages, assistant replies and
compaction summaries; thinking blocks and tool traffic are omitted unless requested.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import sqlite3
import sys
from pathlib import Path

DEFAULT_MAX_CHARS = 40000
DEFAULT_MAX_MESSAGE_CHARS = 8000
DEFAULT_LIST_LIMIT = 20


def default_db_path() -> Path:
    override = os.environ.get("1Z_HOME")
    if override and Path(override).is_absolute():
        return Path(override) / "sessions.db"
    if os.name == "nt":
        home = os.environ.get("USERPROFILE") or os.environ.get("HOME")
    else:
        home = os.environ.get("HOME") or os.environ.get("USERPROFILE")
    if not home:
        home = os.path.expanduser("~")
    return Path(home) / ".1z" / "sessions.db"


def format_time(ms) -> str:
    if ms is None or ms == 0:
        return "—"
    try:
        return dt.datetime.fromtimestamp(int(ms) / 1000.0).astimezone().strftime("%Y-%m-%d %H:%M")
    except (OverflowError, OSError, ValueError):
        return str(ms)


def connect_read_only(db_path: Path) -> sqlite3.Connection:
    if not db_path.is_file():
        raise SystemExit(
            f"找不到会话数据库：{db_path}\n"
            "请确认 1z 已启动过，或通过 1Z_HOME 指定数据目录，或使用 --db 显式传入路径。"
        )
    try:
        uri = db_path.resolve().as_uri() + "?mode=ro"
        conn = sqlite3.connect(uri, uri=True)
        conn.row_factory = sqlite3.Row
        conn.execute("PRAGMA query_only = ON")
        return conn
    except sqlite3.Error as err:
        raise SystemExit(f"无法以只读方式打开会话数据库 {db_path}：{err}")


def escape_like(text: str) -> str:
    return text.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_")


def fetch_session(conn: sqlite3.Connection, query: str):
    query = query.strip()
    if not query:
        raise SystemExit("请提供对话 ID，或使用 --list 查看最近的对话。")
    columns = (
        "id, title, workspace, created_at, updated_at, model, parent_id, tags, mode, message_count"
    )
    exact = conn.execute(
        f"SELECT {columns} FROM sessions WHERE lower(id) = lower(?)",
        (query,),
    ).fetchone()
    if exact is not None:
        return exact
    rows = conn.execute(
        f"SELECT {columns} FROM sessions WHERE lower(id) LIKE lower(?) ESCAPE '\\' "
        "ORDER BY updated_at DESC",
        (escape_like(query) + "%",),
    ).fetchall()
    if len(rows) == 1:
        return rows[0]
    if len(rows) > 1:
        lines = ["对话 ID 前缀不唯一，匹配到多个对话，请提供更完整的 ID："]
        lines.extend(
            f"- {row['id']}  {format_time(row['updated_at'])}  {row['title']}" for row in rows
        )
        raise SystemExit("\n".join(lines))
    raise SystemExit(
        f"找不到对话：{query}\n可以使用 --list 查看最近的对话 ID，或确认 1Z_HOME / --db 是否指向正确的 sessions.db。"
    )


def list_sessions(conn: sqlite3.Connection, limit: int) -> str:
    if limit <= 0:
        raise SystemExit("--list 的数量必须大于 0。")
    try:
        rows = conn.execute(
            "SELECT id, title, workspace, updated_at, message_count "
            "FROM sessions ORDER BY updated_at DESC, id DESC LIMIT ?",
            (limit,),
        ).fetchall()
    except sqlite3.Error as err:
        raise SystemExit(f"读取会话列表失败：{err}")
    if not rows:
        return "（没有对话）"
    lines = []
    for row in rows:
        title = " ".join(str(row["title"] or "").split()) or "（无标题）"
        workspace = row["workspace"] or ""
        lines.append(
            f"- {row['id']} | {format_time(row['updated_at'])} | {row['message_count']} 条消息 | "
            f"{title} | {workspace}"
        )
    return "\n".join(lines)


def short_json(value, limit: int = 240) -> str:
    try:
        text = json.dumps(value, ensure_ascii=False)
    except (TypeError, ValueError):
        text = str(value)
    text = " ".join(text.split())
    if len(text) > limit:
        text = text[:limit] + "…"
    return text


def text_from_blocks(content, include_thinking: bool, include_tools: bool) -> str:
    if content is None:
        return ""
    if isinstance(content, str):
        return content
    if not isinstance(content, list):
        return str(content)
    parts = []
    for block in content:
        if isinstance(block, str):
            if block.strip():
                parts.append(block)
            continue
        if not isinstance(block, dict):
            continue
        kind = block.get("type")
        if kind == "text":
            text = block.get("text")
            if text:
                parts.append(str(text))
        elif kind == "image":
            parts.append("[图片]")
        elif kind == "thinking":
            if include_thinking:
                thinking = block.get("thinking") or block.get("text")
                if thinking:
                    parts.append(f"[思考]\n{thinking}")
        elif kind in ("toolCall", "tool_call"):
            if include_tools:
                name = block.get("name") or "unknown"
                arguments = block.get("arguments")
                parts.append(f"[调用工具 {name}] {short_json(arguments)}")
        else:
            if isinstance(block.get("text"), str) and block["text"]:
                parts.append(block["text"])
    return "\n".join(part for part in parts if part and part.strip())


def parse_payload(kind: str, payload: str):
    try:
        data = json.loads(payload)
    except (TypeError, ValueError):
        return None
    if not isinstance(data, dict):
        return None
    return data


def extract_entries(messages, include_thinking: bool, include_tools: bool):
    entries = []
    for row in messages:
        kind = row["kind"]
        data = parse_payload(kind, row["payload"])
        if data is None:
            continue
        timestamp = data.get("timestamp") or 0
        if kind == "user":
            text = text_from_blocks(data.get("content"), include_thinking, include_tools).strip()
            if text:
                entries.append({"kind": "user", "label": "用户", "time": timestamp, "text": text})
        elif kind == "assistant":
            text = text_from_blocks(data.get("content"), include_thinking, include_tools).strip()
            error = data.get("errorMessage") or data.get("error_message")
            if error:
                notice = f"[模型错误] {error}"
                text = f"{text}\n{notice}".strip()
            if text:
                entries.append({"kind": "assistant", "label": "助手", "time": timestamp, "text": text})
        elif kind == "tool_result":
            if include_tools:
                content = data.get("content")
                text = text_from_blocks(content, include_thinking, include_tools).strip()
                tool_name = data.get("toolName") or data.get("tool_name") or "tool"
                error = "（失败）" if data.get("isError") or data.get("is_error") else ""
                if text:
                    entries.append(
                        {
                            "kind": "tool",
                            "label": f"工具结果 · {tool_name}{error}",
                            "time": timestamp,
                            "text": text,
                        }
                    )
        elif kind == "custom":
            role = data.get("role") or "custom"
            text = text_from_blocks(data.get("content"), include_thinking, include_tools).strip()
            if text:
                label = "上下文压缩摘要" if role == "compactionSummary" else f"自定义消息 · {role}"
                entries.append(
                    {"kind": "custom", "label": label, "time": timestamp, "text": text}
                )
    return entries


def truncate_text(text: str, limit: int) -> str:
    if limit <= 0 or len(text) <= limit:
        return text
    return text[:limit].rstrip() + "\n…（内容过长，已截断）"


def render_entries(entries, max_message_chars: int, max_chars: int) -> tuple[str, str | None]:
    blocks = []
    for entry in entries:
        text = truncate_text(entry["text"], max_message_chars)
        blocks.append(f"## {entry['label']} · {format_time(entry['time'])}\n\n{text}")
    if not blocks:
        return "（没有可展示的消息）", None
    note = None
    if max_chars > 0:
        separator = "\n\n"
        total = sum(len(block) for block in blocks) + len(separator) * max(len(blocks) - 1, 0)
        if total > max_chars:
            head_budget = max(1, max_chars // 4)
            tail_budget = max(1, max_chars - head_budget)
            head_blocks = []
            used = 0
            head_count = 0
            for block in blocks:
                extra = len(block) + (len(separator) if head_blocks else 0)
                if used + extra > head_budget:
                    break
                head_blocks.append(block)
                used += extra
                head_count += 1
            if not head_blocks:
                head_blocks = [blocks[0][:head_budget].rstrip() + "\n…（开头消息过长，已截断）"]
                head_count = 1
            tail_blocks = []
            used = 0
            tail_start = len(blocks)
            for index in range(len(blocks) - 1, head_count - 1, -1):
                block = blocks[index]
                extra = len(block) + (len(separator) if tail_blocks else 0)
                if used + extra > tail_budget:
                    if not tail_blocks:
                        tail_blocks = [
                            "…（结尾消息过长，已截断）\n" + block[-tail_budget:].lstrip()
                        ]
                        tail_start = index
                    break
                tail_blocks.append(block)
                used += extra
                tail_start = index
            tail_blocks.reverse()
            omitted = max(0, tail_start - head_count)
            parts = head_blocks
            if omitted > 0:
                parts.append(f"…（中间省略 {omitted} 条消息，可增大 --max-chars 或使用 --last-turns）…")
            parts.extend(tail_blocks)
            note = (
                f"输出因长度限制已截断：保留前 {head_count} 条与后 {len(tail_blocks)} 条消息。"
                "可增大 --max-chars（设为 0 表示不限制）或使用 --last-turns 查看最近轮次。"
            )
            return "\n\n".join(parts), note
    return "\n\n".join(blocks), note


def render_session(conn: sqlite3.Connection, row, args) -> str:
    tags = []
    try:
        parsed_tags = json.loads(row["tags"] or "[]")
        if isinstance(parsed_tags, list):
            tags = [str(tag) for tag in parsed_tags]
    except (TypeError, ValueError):
        pass

    header = [
        f"# 对话 {row['id']}",
        "",
        f"- 标题：{row['title'] or '（无标题）'}",
        f"- 工作区：{row['workspace'] or '—'}",
        f"- 创建时间：{format_time(row['created_at'])}",
        f"- 更新时间：{format_time(row['updated_at'])}",
        f"- 模式：{row['mode'] or '—'}",
        f"- 消息数：{row['message_count']}",
    ]
    if row["model"]:
        header.append(f"- 模型：{row['model']}")
    if row["parent_id"]:
        header.append(f"- 父对话：{row['parent_id']}")
    if tags:
        header.append(f"- 标签：{', '.join(tags)}")

    try:
        messages = conn.execute(
            "SELECT sm.seq, mp.kind, mp.payload "
            "FROM session_messages sm "
            "JOIN message_payloads mp ON mp.id = sm.message_id "
            "WHERE sm.session_id = ? ORDER BY sm.seq",
            (row["id"],),
        ).fetchall()
    except sqlite3.Error as err:
        raise SystemExit(f"读取对话消息失败：{err}")

    entries = extract_entries(messages, args.include_thinking, args.include_tools)
    if args.last_turns and args.last_turns > 0:
        user_indices = [index for index, entry in enumerate(entries) if entry["kind"] == "user"]
        if user_indices:
            start = user_indices[-args.last_turns] if len(user_indices) > args.last_turns else 0
            entries = entries[start:]

    transcript, note = render_entries(entries, args.max_message_chars, args.max_chars)
    parts = ["\n".join(header), "", "## 对话记录", "", transcript]
    if note:
        parts.extend(["", f"> {note}"])
    return "\n".join(parts)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="只读查看 1z 本地会话数据库中指定对话的内容与结论。",
    )
    parser.add_argument("session_id", nargs="?", help="对话 ID（可复制自侧栏右键菜单，也支持唯一前缀）")
    parser.add_argument("--list", nargs="?", const=DEFAULT_LIST_LIMIT, type=int, default=None,
                        help=f"列出最近的对话（默认 {DEFAULT_LIST_LIMIT} 条）")
    parser.add_argument("--db", help="显式指定 sessions.db 路径（默认按 1Z_HOME 或 ~/.1z 解析）")
    parser.add_argument("--last-turns", type=int, default=0, metavar="N",
                        help="只输出最后 N 个用户轮次（默认全部）")
    parser.add_argument("--max-chars", type=int, default=DEFAULT_MAX_CHARS,
                        help=f"对话记录总长度上限（默认 {DEFAULT_MAX_CHARS}，0 表示不限制）")
    parser.add_argument("--max-message-chars", type=int, default=DEFAULT_MAX_MESSAGE_CHARS,
                        help=f"单条消息长度上限（默认 {DEFAULT_MAX_MESSAGE_CHARS}，0 表示不限制）")
    parser.add_argument("--include-thinking", action="store_true", help="包含模型思考内容")
    parser.add_argument("--include-tools", action="store_true", help="包含工具调用与工具结果")
    return parser


def main(argv=None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.list is None and not args.session_id:
        parser.print_help()
        return 2
    db_path = Path(args.db).expanduser() if args.db else default_db_path()
    conn = connect_read_only(db_path)
    try:
        if args.list is not None:
            print(list_sessions(conn, args.list))
            return 0
        row = fetch_session(conn, args.session_id)
        print(render_session(conn, row, args))
        return 0
    except sqlite3.Error as err:
        print(f"读取会话数据库失败：{err}", file=sys.stderr)
        return 1
    finally:
        conn.close()


if __name__ == "__main__":
    raise SystemExit(main())
