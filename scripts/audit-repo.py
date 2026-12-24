#!/usr/bin/env python3
"""Auditoria de segurança pré-commit / pré-release do Disgraçord.

Bloqueia vazamento acidental de segredos, credenciais Cloudflare, URLs pessoais
de Workers, caminhos locais absolutos (C:\\Users\\..., D:\\...) e chaves privadas.
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

FORBIDDEN_FILENAMES = {
    ".dev.vars",
    "secrets.json",
    "secrets.env",
}

FORBIDDEN_EXTENSIONS = {".key", ".pem", ".sec", ".p12", ".pfx"}

# Padrões que nunca devem aparecer em arquivos rastreados no repositório público.
PATTERNS: list[tuple[str, re.Pattern[str]]] = [
    ("Windows user path", re.compile(r"(?i)[A-Z]:[/\\]Users[/\\][^\s\"'`]+")),
    ("Local developer drive path", re.compile(r"(?i)D:[/\\](?:Developer|cargo-temp)[/\\]")),
    ("Cloudflare workers.dev personal URL", re.compile(r"https?://[a-z0-9-]+\.[a-z0-9-]+\.workers\.dev", re.I)),
    ("Private key block", re.compile(r"-----BEGIN (?:OPENSSH |RSA |EC |)PRIVATE KEY-----")),
    ("Minisign secret key", re.compile(r"untrusted comment: minisign encrypted secret key")),
    ("Disgracord live invite token", re.compile(r"\bDG1-[A-Za-z0-9_-]{24,}\b")),
    ("Bearer secret literal", re.compile(r"Authorization[\"']?\s*[:=]\s*[\"']Bearer\s+[A-Za-z0-9._-]{20,}")),
    ("Cloudflare account_id literal", re.compile(r"account_id\s*[:=]\s*[\"'][0-9a-f]{32}[\"']", re.I)),
    ("Cloudflare API token env literal", re.compile(r"CLOUDFLARE_API_TOKEN\s*=\s*[\"']?[A-Za-z0-9_-]{30,}")),
    ("SFU secret literal", re.compile(r"SFU_APP_SECRET\s*[:=]\s*[\"'][A-Za-z0-9_-]{16,}[\"']")),
    ("Auth secret literal", re.compile(r"(?:GOOGLE_CLIENT_SECRET|BETTER_AUTH_SECRET)[\"']?\s*[:=]\s*[\"']?[A-Za-z0-9_+/=-]{12,}")),
    ("Google OAuth client secret", re.compile(r"\bGOCSPX-[A-Za-z0-9_-]{20,}")),
    ("Cloudflare D1 database_id literal", re.compile(r"database_id[\"']?\s*[:=]\s*[\"'][0-9a-f]{8}-[0-9a-f-]{27}[\"']", re.I)),
]

IGNORED_DIRS = {".git", "target", "node_modules", ".cf", ".wrangler", "dist"}
SELF_PATH = Path(__file__).resolve()


def list_files() -> list[Path]:
    """Usa `git ls-files` quando há repositório Git; caso contrário caminha no diretório."""
    try:
        out = subprocess.check_output(
            ["git", "ls-files", "-z"],
            cwd=ROOT,
            stderr=subprocess.DEVNULL,
        )
        return [ROOT / p for p in out.decode("utf-8").split("\0") if p]
    except Exception:
        files: list[Path] = []
        for path in ROOT.rglob("*"):
            if any(part in IGNORED_DIRS for part in path.parts):
                continue
            if path.is_file():
                files.append(path)
        return files


def main() -> int:
    findings: list[str] = []

    for path in list_files():
        if path.resolve() == SELF_PATH:
            continue

        rel = path.relative_to(ROOT).as_posix()

        if path.name in FORBIDDEN_FILENAMES or path.suffix.lower() in FORBIDDEN_EXTENSIONS:
            findings.append(f"[ARQUIVO PROIBIDO] {rel}")
            continue

        try:
            data = path.read_bytes()
        except OSError as exc:
            findings.append(f"[ERRO LEITURA] {rel}: {exc}")
            continue

        if b"\x00" in data[:4096]:
            continue  # ignora binários

        text = data.decode("utf-8", errors="replace")
        for line_no, line in enumerate(text.splitlines(), start=1):
            for label, pattern in PATTERNS:
                if pattern.search(line):
                    findings.append(f"[{label}] {rel}:{line_no}")

    if findings:
        print("FALHA na auditoria de segurança do repositório:", file=sys.stderr)
        for item in findings:
            print(f"  - {item}", file=sys.stderr)
        return 1

    print("OK: nenhum segredo, caminho local ou credencial encontrado.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
