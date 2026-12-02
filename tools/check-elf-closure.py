#!/usr/bin/env python3
"""Prove that ELF binaries will load inside an overlay of layer stage dirs — before baking them.

    tools/check-elf-closure.py --root <upper-stage> [--root <lower-stage> ...] <abs-path-in-image>...

Each `--root` is a staged layer tree, upper first (overlay order: the runtime layer above
`wolfi-base`). Each positional is a path INSIDE the composed image (e.g.
/opt/rhypedb/bin/rhypedb-server). For every such ELF, and transitively every library it needs,
it checks that:
  - the program interpreter (PT_INTERP) exists in the image;
  - every DT_NEEDED library resolves on the dynamic loader's search path inside the image
    (DT_RUNPATH/DT_RPATH incl. $ORIGIN, then /lib, /usr/lib, /lib64, /usr/lib64) — never the host's;
  - every versioned dependency (e.g. GLIBC_2.38 from libc.so.6) is DEFINED by the library that
    resolves, so a binary linked against a newer glibc than the base ships fails HERE, at bake
    time, not as a DB that can't embed in production.
Symlinks (absolute ones included) resolve inside the composed image. Pure stdlib; ELF64 LE only.
Exit 0 and a one-line summary when the closure is complete; 1 with every problem otherwise.
"""

from __future__ import annotations

import argparse
import posixpath
import struct
import sys
from dataclasses import dataclass, field
from pathlib import Path

DEFAULT_LIB_DIRS = ("/lib", "/usr/lib", "/lib64", "/usr/lib64")
SHT_DYNAMIC, SHT_GNU_VERDEF, SHT_GNU_VERNEED = 6, 0x6FFFFFFD, 0x6FFFFFFE
PT_INTERP = 3
DT_NEEDED, DT_RPATH, DT_RUNPATH = 1, 15, 29
EM_X86_64 = 62


class NotElf(Exception):
    pass


@dataclass
class ElfInfo:
    interp: str | None = None
    needed: list[str] = field(default_factory=list)
    search: list[str] = field(default_factory=list)  # RUNPATH/RPATH entries (raw, may hold $ORIGIN)
    verneed: dict[str, set[str]] = field(default_factory=dict)  # file -> versions required
    verdef: set[str] = field(default_factory=set)  # versions this object defines


def _cstr(blob: bytes, off: int) -> str:
    end = blob.index(b"\0", off)
    return blob[off:end].decode()


def parse_elf(data: bytes) -> ElfInfo:
    if data[:4] != b"\x7fELF":
        raise NotElf("not an ELF file")
    if data[4] != 2 or data[5] != 1:
        raise NotElf("not ELF64 little-endian")
    (e_machine,) = struct.unpack_from("<H", data, 18)
    if e_machine != EM_X86_64:
        raise NotElf(f"machine {e_machine} is not x86-64")
    e_phoff, e_shoff = struct.unpack_from("<QQ", data, 32)
    e_phentsize, e_phnum, e_shentsize, e_shnum = struct.unpack_from("<HHHH", data, 54)
    info = ElfInfo()

    for i in range(e_phnum):
        p_type, _flags, p_offset, _va, _pa, p_filesz = struct.unpack_from("<IIQQQQ", data, e_phoff + i * e_phentsize)
        if p_type == PT_INTERP:
            info.interp = data[p_offset : p_offset + p_filesz].rstrip(b"\0").decode()

    sections = []
    for i in range(e_shnum):
        (_name, sh_type, _fl, _addr, sh_offset, sh_size, sh_link, sh_info, _al, _es) = struct.unpack_from(
            "<IIQQQQIIQQ", data, e_shoff + i * e_shentsize
        )
        sections.append((sh_type, sh_offset, sh_size, sh_link, sh_info))

    def strtab(link: int) -> bytes:
        _t, off, size, _l, _i = sections[link]
        return data[off : off + size]

    for sh_type, off, size, link, count in sections:
        if sh_type == SHT_DYNAMIC:
            strs = strtab(link)
            for j in range(size // 16):
                tag, val = struct.unpack_from("<qQ", data, off + j * 16)
                if tag == DT_NEEDED:
                    info.needed.append(_cstr(strs, val))
                elif tag in (DT_RPATH, DT_RUNPATH):
                    info.search.extend(p for p in _cstr(strs, val).split(":") if p)
        elif sh_type == SHT_GNU_VERNEED:
            strs, pos = strtab(link), off
            for _ in range(count):
                _ver, cnt, vn_file, vn_aux, vn_next = struct.unpack_from("<HHIII", data, pos)
                wanted = info.verneed.setdefault(_cstr(strs, vn_file), set())
                apos = pos + vn_aux
                for _ in range(cnt):
                    _hash, _flags, _other, vna_name, vna_next = struct.unpack_from("<IHHII", data, apos)
                    wanted.add(_cstr(strs, vna_name))
                    apos += vna_next
                pos += vn_next
        elif sh_type == SHT_GNU_VERDEF:
            strs, pos = strtab(link), off
            for _ in range(count):
                _ver, _flags, _ndx, cnt, _hash, vd_aux, vd_next = struct.unpack_from("<HHHHIII", data, pos)
                if cnt:
                    (vda_name, _vda_next) = struct.unpack_from("<II", data, pos + vd_aux)
                    info.verdef.add(_cstr(strs, vda_name))  # first aux = the version's own name
                pos += vd_next
    return info


class Image:
    """A read-only overlay view over stage dirs (first root wins), symlinks resolved inside it."""

    def __init__(self, roots: list[Path]):
        self.roots = roots

    def _entry(self, path: str) -> tuple[Path, int] | None:
        rel = path.lstrip("/")
        for n, root in enumerate(self.roots):
            p = root / rel
            if p.is_symlink() or p.exists():
                return p, n
        return None

    def resolve(self, path: str, depth: int = 0) -> tuple[Path, int] | None:
        """Host path + root index of the regular file at image path `path`, following symlinks
        (absolute or relative, at any component) inside the image."""
        if depth > 40:
            return None
        parts = [p for p in posixpath.normpath(path).split("/") if p]
        cur, hit = "/", None
        for i, part in enumerate(parts):
            cand = posixpath.join(cur, part)
            hit = self._entry(cand)
            if hit is None:
                return None
            if hit[0].is_symlink():
                target = str(hit[0].readlink())
                base = target if target.startswith("/") else posixpath.join(cur, target)
                return self.resolve(posixpath.join(base, *parts[i + 1 :]), depth + 1)
            cur = cand
        return hit if hit is not None and hit[0].is_file() else None


def check(roots: list[Path], targets: list[str]) -> tuple[list[str], dict[str, int]]:
    """(problems, {resolved image path: root index}) for the transitive closure of `targets`."""
    image = Image(roots)
    problems: list[str] = []
    loaded: dict[str, int] = {}
    parsed: dict[str, ElfInfo] = {}
    queue = [(t, "(target)") for t in targets]

    def load(path: str, why: str) -> ElfInfo | None:
        if path in parsed:
            return parsed[path]
        hit = image.resolve(path)
        if hit is None:
            problems.append(f"{path}: not found in the image ({why})")
            return None
        try:
            info = parse_elf(hit[0].read_bytes())
        except (NotElf, struct.error, ValueError, IndexError) as e:
            problems.append(f"{path}: {e}")
            return None
        parsed[path], loaded[path] = info, hit[1]
        return info

    while queue:
        path, why = queue.pop()
        if path in parsed:
            continue
        info = load(path, why)
        if info is None:
            continue
        if info.interp and image.resolve(info.interp) is None:
            problems.append(f"{path}: interpreter {info.interp} not in the image")
        origin = posixpath.dirname(path)
        dirs = [d.replace("$ORIGIN", origin).replace("${ORIGIN}", origin) for d in info.search]
        dirs += DEFAULT_LIB_DIRS
        resolved: dict[str, str] = {}
        for lib in info.needed:
            where = next((posixpath.join(d, lib) for d in dirs if image.resolve(posixpath.join(d, lib))), None)
            if where is None:
                problems.append(f"{path}: needs {lib}, not found on the loader path in the image")
                continue
            resolved[lib] = where
            queue.append((where, f"needed by {path}"))
        for lib, versions in sorted(info.verneed.items()):
            where = resolved.get(lib)
            dep = load(where, f"versions needed by {path}") if where else None
            if dep is None:
                continue
            for v in sorted(versions - dep.verdef):
                problems.append(f"{path}: needs {v} from {lib}, which {where} does not define")
    return problems, loaded


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--root", action="append", type=Path, required=True, help="stage dir, upper first")
    ap.add_argument("targets", nargs="+", help="absolute paths inside the composed image")
    args = ap.parse_args(argv)
    problems, loaded = check(args.root, args.targets)
    if problems:
        for p in problems:
            print(f"[elf-closure] {p}", file=sys.stderr)
        return 1
    per_root = [sum(1 for n in loaded.values() if n == i) for i in range(len(args.root))]
    print(f"[elf-closure] ok: {len(loaded)} objects ({', '.join(f'{c} from {r}' for c, r in zip(per_root, args.root))})")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
