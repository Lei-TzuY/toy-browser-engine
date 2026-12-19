#!/usr/bin/env python3
"""Hosted-Windows real-window smoke for confined Worker timers and animation frames.

This is intentionally gated to an exclusive GitHub-hosted runner. It launches
only an owned toy-browser HWND and a generated local HTML fixture.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
import time

from PIL import Image

from native_support import WindowsToy, digest


def sample(toy, path, point):
    toy.screenshot(path)
    with Image.open(path) as frame:
        if frame.size != (800, 668):
            raise RuntimeError(f"unexpected owned-window client size: {frame.size}")
        return frame.convert("RGB").getpixel(point)


def wait_for_pixel(toy, output, label, point, expected, timeout):
    deadline = time.monotonic() + timeout
    last = None
    screenshot = output / f"{label}.png"
    while time.monotonic() < deadline:
        last = sample(toy, screenshot, point)
        if last == expected:
            return {
                "label": label,
                "pixel": list(last),
                "screenshot": str(screenshot),
                "screenshot_sha256": digest(screenshot),
                "wait_seconds": round(timeout - max(0.0, deadline - time.monotonic()), 3),
            }
        time.sleep(0.05)
    raise RuntimeError(f"{label} did not reach {expected}; last pixel={last}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    if sys.platform != "win32":
        parser.error("native Windows only")
    if os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        parser.error("SELF_HOSTED_REFUSED")
    if os.environ.get("GITHUB_ACTIONS") != "true":
        parser.error("NOT_CI_REFUSED")
    if os.environ.get("GITHUB_REPOSITORY") != "Lei-TzuY/toy-browser-engine":
        parser.error("WRONG_REPOSITORY_REFUSED")

    binary = args.binary.resolve(strict=True)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    site = output / "site"
    site.mkdir()
    fixture = site / "event-loop.html"
    fixture.write_text(
        """<!doctype html>
<html><head><meta charset="utf-8"><title>EventLoopFixture</title>
<style>
html, body { margin: 0; padding: 0; }
body { margin: 8px; }
.marker { display: block; width: 180px; height: 40px;
          color: white; background: rgb(204, 51, 51); }
#timer { margin-top: 12px; }
</style></head><body>
<div id="raf" class="marker">RAF PENDING</div>
<div id="timer" class="marker">TIMER PENDING</div>
<script>
const raf = document.getElementById("raf");
const timer = document.getElementById("timer");
let frames = 0;
function advanceFrame() {
  frames++;
  if (frames >= 60) {
    raf.style.backgroundColor = "rgb(0, 0, 255)";
    raf.textContent = "RAF PASS";
  } else {
    requestAnimationFrame(advanceFrame);
  }
}
requestAnimationFrame(advanceFrame);
setTimeout(function () {
  timer.style.backgroundColor = "rgb(0, 170, 0)";
  timer.textContent = "TIMER PASS";
}, 2200);
</script></body></html>
""",
        encoding="utf-8",
    )

    toy = None
    receipt = {
        "status": "FAIL",
        "binary": str(binary),
        "binary_sha256": digest(binary),
        "fixture": str(fixture),
        "fixture_sha256": hashlib.sha256(fixture.read_bytes()).hexdigest(),
        "runner_environment": os.environ.get("RUNNER_ENVIRONMENT"),
        "scope": "confined Worker; real Win32 owned-window screenshots; generated local fixture; no IME claim",
        "checks": [],
    }
    try:
        toy = WindowsToy(binary, fixture.as_uri(), output / "browser", sandboxed=True)
        receipt["capabilities"] = toy.capabilities
        if not toy.capabilities.get("sandboxed_renderer"):
            raise RuntimeError("adapter did not launch --sandboxed-renderer")

        # Page coordinates are converted to this adapter's owned client space.
        # Sample away from glyphs so only the CSS background color matters.
        raf_point = (170, 68 + 28)
        timer_point = (170, 68 + 80)
        raf = wait_for_pixel(
            toy, output, "raf-painted", raf_point, (0, 0, 255), timeout=4.0
        )
        receipt["checks"].append("self-rescheduling requestAnimationFrame reached painted blue state")
        receipt["raf"] = raf

        timer = wait_for_pixel(
            toy, output, "timer-painted", timer_point, (0, 170, 0), timeout=4.0
        )
        receipt["checks"].append("setTimeout callback reached painted green state")
        receipt["timer"] = timer
        receipt["status"] = "PASS"
    except Exception as error:
        receipt["error"] = repr(error)
        raise
    finally:
        if toy is not None:
            toy.close()
            receipt["actions"] = toy.actions
        output.joinpath("receipt.json").write_text(
            json.dumps(receipt, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )


if __name__ == "__main__":
    raise SystemExit(main())
