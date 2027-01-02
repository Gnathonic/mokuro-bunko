"""Score the three nested Bunko OCR presets on JMangaBench_Read v1.3.3.
Run in the benchmark directory. See docs/rust-port/MODELS.md for inputs.
"""
import argparse
import json
import sys
import zipfile
from pathlib import Path


def records(path):
    with open(path, encoding="utf8") as stream:
        for line in stream:
            yield json.loads(line)


def index(rows, field):
    result = {}
    for row in rows:
        key = row["key"]
        if key in result:
            raise ValueError(f"duplicate key {key}")
        result[key] = row[field]
    return result


def require_same(actual, expected):
    if set(actual) != set(expected):
        raise ValueError(f"unexpected keys: {len(set(actual)-set(expected))} extra, "
                         f"{len(set(expected)-set(actual))} missing")


def prepare(path, misses):
    found = set()
    with zipfile.ZipFile(path, "x") as out:
        for archive in sorted(Path("cbz/read").glob("vol_*.cbz")):
            with zipfile.ZipFile(archive) as source:
                for name in source.namelist():
                    key = Path(name).stem
                    if key in misses:
                        if key in found:
                            raise ValueError(f"duplicate crop {key}")
                        found.add(key)
                        out.writestr(name, source.read(name))
    require_same(found, misses)


def report(rows, essential, comprehensive, everything, legacy):
    """Paired percentile intervals, resampling source pages with replacement."""
    import numpy as np

    keys = {r["key"] for r in rows}
    pages = {pid: i for i, pid in enumerate(sorted({r["page_id"] for r in rows}))}
    values = [keys, essential, comprehensive, everything, legacy]
    totals = np.zeros((len(pages), len(values)), dtype=np.int64)
    for r in rows:
        totals[pages[r["page_id"]]] += [r["key"] in group for group in values]

    def statistics(counts):
        shares = 100 * counts[:, 1:] / counts[:, :1]
        return np.column_stack((shares[:, :3], shares[:, 1] - shares[:, 0],
                                shares[:, 2] - shares[:, 1], shares[:, 2] - shares[:, 3]))

    rng = np.random.default_rng(804)
    samples = []
    for _ in range(100):
        ids = rng.integers(len(pages), size=(100, len(pages)))
        samples.append(statistics(totals[ids].sum(axis=1)))
    lo, hi = np.percentile(np.vstack(samples), [2.5, 97.5], axis=0)
    estimates = statistics(totals.sum(axis=0, keepdims=True))[0]
    print(f"{len(keys)} boxes, {len(pages)} pages")
    labels = ("Essential", "Comprehensive", "Everything", "Comprehensive - Essential",
              "Everything - Comprehensive", "Everything - legacy")
    for label, estimate, low, high in zip(labels, estimates, lo, hi):
        print(f"{label}: {estimate:.3f} [{low:.3f}, {high:.3f}]")
    print("Total, Essential, Comprehensive, Everything, legacy")
    print(totals.sum(axis=0))
    print("Unique to current vs legacy:", len(everything - legacy), len(legacy - everything))
    # Audit the benchmark mix without reweighting the main result.
    for label, group in [
        ("printed", {r["key"] for r in rows if r["printed"]}),
        ("other", {r["key"] for r in rows if not r["printed"]}),
        ("human-confirmed", {r["key"] for r in rows if r["gold"]}),
    ]:
        print(label, [len(group & v) for v in values])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--prepare", type=Path)
    mode.add_argument("--score", type=Path)
    args = parser.parse_args()
    sys.path.insert(0, "JMangaBench_Read/eval/normalize")
    from rin import normalize_rin

    rows = list(records("JMangaBench_Read/data/gt.jsonl"))
    truth = index(rows, "text_rin")
    if len(truth) != 7789:
        raise ValueError("expected the 7,789 main benchmark boxes")

    def matches(predictions):
        return {k for k, v in predictions.items() if normalize_rin(v) == truth[k]}

    def exact(path):
        predictions = index(records(path), "pred")
        require_same(predictions, truth)
        return matches(predictions)

    essential = exact("out/read/pred_rust_ppocr_manga_line.jsonl") | exact(
        "out/read/pred_rust_charspot_small___detector_animetext_blocks___stage_workers_detect_4_line.jsonl")
    comprehensive = essential | exact("out/read/pred_rust_hayai_nova_line.jsonl") | exact(
        "m5/out/read/pred_r16_animetext.jsonl")
    misses = truth.keys() - comprehensive
    print(f"Boxes still missing after Comprehensive: {len(misses)}")
    if args.prepare:
        prepare(args.prepare, misses)
        return
    with args.score.open() as f:
        data = json.load(f)
    engine = data["ocr_engine"]
    if (engine["id"], engine["detector"], engine["precision"]) != ("paddle-manga", "animetext-blocks", "fp32"):
        raise ValueError("expected Paddle with AnimeText in fp32")
    predictions = index(
        (
            {
                "key": Path(page["img_path"]).stem,
                "pred": "".join(line for block in page["blocks"] for line in block["lines"]),
            }
            for page in data["pages"]
        ),
        "pred",
    )
    require_same(predictions, misses)
    everything = comprehensive | matches(predictions)
    legacy = comprehensive | exact("out/read/pred_rust_paddle_manga_line.jsonl")
    report(rows, essential, comprehensive, everything, legacy)


if __name__ == "__main__":
    main()
