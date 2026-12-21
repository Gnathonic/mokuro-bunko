"""Write crates/mokuro-bunko/src/shipped_models.txt: every model file a release of 0.7 or
later put in the model store, from the manifests in the release tags and in this checkout.

A row: `now` or `old` (no manifest of this checkout names the path, whatever features it is
built with), sha256, size, the path in the store, and for a package the folder it is
unpacked to. `mokuro-bunko models unused` calls a file an earlier release's model only when
it is an `old` row, digest included; the test `the_table_holds_every_model_of_this_release` says when to
run this again. Run it from the repository, with the release tags fetched. A row that is in
the file already is never lost, whatever tags are here.
"""

import json
import re
import subprocess
import sys

OCR = "crates/bunko-ocr/src/"
OUT = "crates/mokuro-bunko/src/shipped_models.txt"
JSON = ["torch", "textbox_torch", "detector_torch", "vulkan"]


def git(*args):
    return subprocess.run(["git", *args], capture_output=True, text=True, check=True).stdout


def read(tag, name):
    if tag is None:
        with open(OCR + name, encoding="utf-8") as f:
            return f.read()
    if not git("ls-tree", "--name-only", tag, OCR + name):
        return None  # Not in that release.
    return git("show", f"{tag}:{OCR}{name}")


def number(s):
    return int(s.replace("_", ""))


def rows(tag):
    """{path: (sha256, size, unpack_to)} of one release (None: this checkout)."""
    out = {}
    for name in JSON:
        text = read(tag, f"{name}_models.json")
        for f in json.loads(text)["files"] if text else []:
            out[f["path"]] = (f["sha256"], f["size"], f.get("unpack_to") or "")
    text = read(tag, "models_release.rs")
    for m in re.finditer(
        r'\n        file: "([^"]+)",.*?size: ([\d_]+),\s*sha256: "(\w{64})"', text, re.S
    ):
        out[m[1]] = (m[3], number(m[2]), "")
    text = read(tag, "models.rs")
    text = text[: text.index("pub fn engine_files")]
    # ppocr(ID, "<file in the repo>"[, "<stored>"], "<role>", "<sha256>", <size>)
    ppocr = 0
    for m in re.finditer(
        r'ppocr\(\s*PPOCR_\w+,\s*((?:"[^"]+",\s*)+?)"(\w{64})",\s*([\d_]+),', text
    ):
        names = re.findall(r'"([^"]+)"', m[1])
        out["ppocr-manga/" + names[-2].split("/")[-1]] = (m[2], number(m[3]), "")
        ppocr += 1
    assert ppocr == 3, (tag, ppocr)
    # TextboxFile { .., engine, .., stored, .., sha256, size, .. }
    for m in re.finditer(
        r'engine: "([\w-]+)",\s*role: "[\w-]+",\s*file: "[^"]+",\s*stored: "([^"]+)",'
        r'\s*flat: "[^"]+",\s*sha256: "(\w{64})",\s*size: ([\d_]+),',
        text,
    ):
        out[f"{m[1]}/{m[2]}"] = (m[3], number(m[4]), "")
    for m in re.finditer(
        r'path: (?:format!\()?"((?:ctd|animetext)/[^"]+)".*?sha256: "(\w{64})".*?size: ([\d_]+)',
        text,
        re.S,
    ):
        path = m[1].replace("{CTD_FILE}", "comictextdetector.pt.onnx")
        out[path] = (m[2], number(m[3]), "")
    return out


def main():
    tags = [t for t in git("tag").split() if re.match(r"v0\.([7-9]|\d\d)\.", t)]
    if not tags:
        sys.exit("no release tags here: git fetch --tags")
    now = rows(None)
    table = {(p, *r): "now" for p, r in now.items()}
    with open(OUT, encoding="utf-8") as f:
        known = [line.split(" ") for line in f.read().splitlines()]
    earlier = [{w[3]: (w[1], int(w[2]), "".join(w[4:]))} for w in known]
    for release in earlier + [rows(tag) for tag in tags]:
        for path, r in release.items():
            # The same path with other bytes: the store replaces such a file itself.
            if path not in now:
                table[(path, *r)] = "old"
    with open(OUT, "w", encoding="utf-8", newline="\n") as f:
        for (path, sha256, size, unpack), state in sorted(table.items()):
            f.write(" ".join(filter(None, [state, sha256, str(size), path, unpack])) + "\n")
    old = [k for k, v in table.items() if v == "old"]
    print(f"{len(table)} files of {len(tags)} releases, {len(old)} of them old")


main()
