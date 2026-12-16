# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the Rust EXE against the Python trial's actual modules and isolated Qt."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from contextlib import ExitStack
from datetime import datetime
from unittest.mock import patch


def stamp(at):
    return at.isoformat(timespec="microseconds")


def at(raw):
    return datetime.fromisoformat(raw)


def json_lines(path):
    with path.open(encoding="utf-8") as stream:
        for line in stream:
            try:
                yield json.loads(line)
            except json.JSONDecodeError:
                continue


def sample_signal(sample, lut_profile_id):
    return dict(
        at=sample["ts"], completed_at=sample["ts"], percent=sample["percent"],
        voltage_mv=sample["mv"], voltage_raw=sample["voltage_raw"], query_id=sample["query_id"],
        device_id=sample["device_id"], device_uid=sample["device_uid"], model_id=sample["model_id"],
        vid_pid=sample["vid_pid"], model_display_name=sample["model"], lut_profile_id=lut_profile_id,
        brand="ATK", protocol_family=sample["protocol_family"], link_mode=sample["link_mode"],
        link_byte=sample["link_byte"], binding_state="bound", charging_state="unknown",
        receiver_visibility="present", connected=True, outcome="success", elapsed_ms=1,
    )


def failure_rows(root, link, rows, failures, profile_id, expected):
    """Verify the failed queries against actual Dashboard cache and profile selection."""
    from PySide6.QtWidgets import QApplication
    import dashboard
    import hid

    app = QApplication.instance() or QApplication([])
    cursor = 0

    def read_current(_hours=None, limit=None, *, device_uid=None, include_legacy_f1=False, device_link=None):
        current = rows[:cursor]
        if device_link is not None:
            assert device_link == link
        elif device_uid:
            current = [sample for sample in current if sample["device_uid"] == device_uid]
        return current[-limit:] if limit else current

    results = []
    with ExitStack() as ctx:
        ctx.enter_context(patch.object(dashboard, "read_samples", side_effect=read_current))
        ctx.enter_context(patch.object(dashboard.TaskbarBadge, "start", return_value=False))
        ctx.enter_context(patch.object(dashboard.BindingStore, "load_links", return_value={
            link.wired_uid: link, link.wireless_uid: link,
        }))
        ctx.enter_context(patch.object(hid, "enumerate", side_effect=AssertionError("HID enumeration forbidden")))
        ctx.enter_context(patch.object(hid, "device", side_effect=AssertionError("HID open forbidden")))
        window = dashboard.Dashboard(start_worker=False, settings_path=root / "replay.ini")
        try:
            for event in failures:
                t = at(event["at"])
                # On the first frame the Python estimator restores the preceding
                # history. Once live, it only advances on delivered samples.
                if not cursor:
                    while cursor + 1 < len(rows) and rows[cursor + 1]["ts"] <= t:
                        cursor += 1
                while cursor < len(rows) and rows[cursor]["ts"] <= t:
                    cursor += 1
                    sample = sample_signal(rows[cursor - 1], profile_id)
                    window.on_result(dict(sample, last_success=sample))
                if not cursor:
                    raise ValueError("A failure precedes the first sample.")
                last = sample_signal(rows[cursor - 1], profile_id)
                signal = dict(event, at=t, completed_at=t, connected=False, last_success=last)
                window.on_result(signal)
                est = window._last_estimate
                actual_cycle = stamp(window._last_cycle_metrics.cycle_start)
                actual_profile = window.device_selector.currentData()
                assert window.device_selector.count() == 1, event["at"]
                assert window.main_pct.text() == f"{expected[cursor - 1]['display_percent']}%", event["at"]
                assert actual_cycle == expected[cursor - 1]["cycle_start"], event["at"]
                assert actual_profile == expected[cursor - 1]["profile_uid"], event["at"]
                assert est.v_est_mv == expected[cursor - 1]["filtered_mv"], event["at"]
                results.append(dict(expected[cursor - 1], kind="failed_query", query_id=event["query_id"],
                                    at=stamp(t), source_line=None, outcome=event["outcome"],
                                    endpoint_uid=event.get("device_uid") or None,
                                    link_mode=event.get("link_mode") or "unknown", cached=True,
                                    display_percent=int(window.main_pct.text().removesuffix("%")),
                                    filtered_mv=est.v_est_mv, cycle_start=actual_cycle, profile_uid=actual_profile,
                                    charge_held=est.charge_held, full_qualified=est.full_qualified))
        finally:
            window.tray.hide()
            window._cleanup_badge()
            window.deleteLater()
            app.processEvents()
    return results


def compare(args, temp):
    os.environ.update(LOCALAPPDATA=str(temp / "local"), ATK_BATTERY_DATA_DIR=str(temp / "runtime"),
                      QT_QPA_PLATFORM="offscreen")
    os.environ.setdefault("QT_QPA_FONTDIR", str(Path(os.environ["WINDIR"]) / "Fonts"))
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(args.python_source))
    import data_store
    from protocols.registry import BindingStore
    from research import compute_cycle_metrics, format_daily_drain
    from voltage_soc import ATK_F1_V2_ULTIMATE_PROFILE, estimate_series

    profile_id = ATK_F1_V2_ULTIMATE_PROFILE.profile_id
    links = BindingStore(args.links).load_links()
    pair = links[args.endpoint] if args.endpoint else next(iter(set(links.values())))
    if not args.endpoint and len(set(links.values())) != 1:
        raise ValueError("Select one confirmed link with --endpoint.")
    stop = at(args.through)
    first_event = at(args.events_since)
    with patch.object(data_store, "SAMPLES_V2_PATH", args.samples):
        rows = [sample for sample in data_store.read_samples(limit=None, device_link=pair) if sample["ts"] <= stop]
    estimated, _ = estimate_series(rows, lut_profile_id=profile_id)
    expected = []
    for i, r in enumerate(estimated):
        cycle = compute_cycle_metrics(estimated[:i + 1])
        expected.append(dict(
            kind="sample", query_id=r["query_id"], at=stamp(r["ts"]), source_line=r["source_line"],
            outcome="success", link_mode=r["link_mode"], endpoint_uid=r["device_uid"], profile_uid=r["profile_uid"],
            display_percent=r["display_percent"], filtered_mv=r["v_est_mv"], cycle_start=stamp(cycle.cycle_start),
            daily_drain=format_daily_drain(cycle.avg_daily_drain), sag_pending=r["sag_pending"],
            charge_held=r["charge_held"], full_qualified=r["full_qualified"], raw_mv=r["mv"],
            firmware_percent=r["percent"], cached=False,
        ))
    failures = {}
    for file in args.events:
        for event in json_lines(file):
            if not event.get("at") or not event.get("query_id") or event.get("outcome") == "success":
                continue
            if not first_event <= at(event["at"]) <= stop:
                continue
            uid = event.get("device_uid")
            if uid:
                model = pair.model_for(uid)
                if model is None or event.get("model_id") not in (None, model):
                    continue
            elif event["outcome"] != "receiver_absent" or event.get("model_id") is not None:
                continue
            failures.setdefault(event["query_id"], event)
    expected += failure_rows(temp, pair, rows, sorted(failures.values(), key=lambda r: at(r["at"])),
                             profile_id, expected)
    expected.sort(key=lambda r: (at(r["at"]), r["cached"]))

    command = [args.exe, "--samples", args.samples, "--links", args.links, "--through", args.through,
               "--events-since", args.events_since]
    if args.endpoint:
        command += ["--endpoint", args.endpoint]
    for file in args.events:
        command += ["--events", file]
    command = list(map(str, command))
    run = subprocess.run(command, check=True, capture_output=True, text=True, encoding="utf-8", timeout=60)
    if run.stderr:
        print(run.stderr, file=sys.stderr, end="")
    actual = [json.loads(line) for line in run.stdout.splitlines()]
    return expected, actual


def digest(path, limit=None):
    with path.open("rb") as stream:
        if limit is not None:
            return hashlib.sha256(stream.read(limit)).hexdigest()
        return hashlib.file_digest(stream, "sha256").hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("python-source", "exe", "samples", "links", "report-dir", "installed-exe"):
        parser.add_argument(f"--{flag}", type=lambda p: Path(p).resolve(), required=True)
    parser.add_argument("--events", type=lambda p: Path(p).resolve(), action="append", required=True)
    parser.add_argument("--events-since", required=True)
    parser.add_argument("--through", required=True)
    parser.add_argument("--endpoint")
    args = parser.parse_args()

    if args.links.name != "device_links.json":
        parser.error("The Python reference expects the filename device_links.json.")
    paths = [args.samples, args.links, *args.events, args.installed_exe]
    paths += [args.python_source / name for name in ("data_store.py", "voltage_soc.py", "research.py",
              "dashboard.py", "protocols/registry.py", "protocols/types.py", "tests/test_reliability.py")]
    if any(args.report_dir == p.parent for p in paths):
        parser.error("Choose an independent directory for reports.")
    prefixes = {p: p.stat().st_size for p in (args.samples, *args.events)}
    fingerprints = {p: digest(p, prefixes.get(p)) for p in paths}
    with tempfile.TemporaryDirectory(prefix="atk-rust-acceptance-") as tmp:
        baseline, rust = compare(args, Path(tmp))

    changed = [p.name for p in paths if fingerprints[p] != digest(p, prefixes.get(p))]
    if changed:
        raise RuntimeError(f"Input snapshot changed during replay: {', '.join(changed)}")
    # Pair by chronological position so missing rows and ordering errors are visible.
    args.report_dir.mkdir(parents=True, exist_ok=True)
    detail_path = args.report_dir / "replay-comparison.jsonl"
    mismatches = 0
    with detail_path.open("x", encoding="utf-8", newline="\n") as report:
        for i in range(max(len(baseline), len(rust))):
            left = baseline[i] if i < len(baseline) else {}
            right = rust[i] if i < len(rust) else {}
            fields = [key for key in sorted(left.keys() | right.keys()) if left.get(key) != right.get(key)]
            mismatches += bool(fields)
            report.write(json.dumps(dict(row=i + 1, match=not fields, differing_fields=fields,
                                         python=left, rust=right), ensure_ascii=False) + "\n")
    samples = [r for r in baseline if r["kind"] == "sample"]
    failed = [r for r in baseline if r["kind"] == "failed_query"]
    summary = dict(total=len(baseline), rust_total=len(rust), battery_samples=len(samples), failures=len(failed),
                   mismatches=mismatches, linked_profiles=len({r["profile_uid"] for r in samples}),
                   physical_endpoints=len({r["endpoint_uid"] for r in samples}),
                   cycle_starts=list(dict.fromkeys(r["cycle_start"] for r in samples)),
                   sag_pending_samples=sum(r["sag_pending"] for r in samples),
                   daily_drain_samples=sum(r["daily_drain"] != "样本积累中" for r in samples),
                   held_samples=sum(r["charge_held"] for r in samples),
                   raw_inputs_and_installed_program_verified=True, hardware_access=False,
                   trial_exe_sha256=fingerprints[args.installed_exe], replay_exe_sha256=digest(args.exe),
                   python_reference_sha256={p.relative_to(args.python_source).as_posix(): fingerprints[p]
                                            for p in paths if p.is_relative_to(args.python_source)})
    (args.report_dir / "summary.json").write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n",
                                                   encoding="utf-8")
    print(json.dumps(summary, ensure_ascii=False))
    if mismatches:
        sys.exit(1)


if __name__ == "__main__":
    main()
