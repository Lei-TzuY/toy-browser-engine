#!/usr/bin/env python3
"""Real Win32 pointer smoke for the confined Renderer window path.

Runs only on an exclusive GitHub-hosted Windows runner. Uses a throwaway local
file fixture and sends input only to the exact owned browser HWND.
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


def wait_for(predicate, description, timeout=8):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        last = predicate()
        if last:
            return last
        time.sleep(0.05)
    raise RuntimeError(f"timeout waiting for {description}; last={last!r}")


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
    fixture = site / "pointer.html"
    fixture.write_text(
        """<!doctype html>
<html><head><meta charset="utf-8"><title>PointerFixture</title>
<style>
body { margin: 8px; }
#target { display: block; width: 180px; height: 90px; color: white;
          background: #cc3333; border: 0; }
#target:hover { background: #0000ff; }
#target:active { background: #00aa00; }
</style></head><body>
<button id="target">Pointer target</button>
<script>
const target = document.getElementById("target");
const events = [];
function record(e) {
  const pointer = e.pointerType ? ":" + e.pointerId + ":" + e.pointerType + ":" + e.isPrimary + ":" + e.pressure : "";
  events.push(e.type + ":" + e.button + ":" + e.buttons + ":" + e.clientX + ":" + e.clientY + pointer);
  document.title = "PointerFixture|" + events.join(",");
}
target.addEventListener("pointerover", record);
target.addEventListener("mouseover", record);
target.addEventListener("pointerenter", record);
target.addEventListener("mouseenter", record);
target.addEventListener("pointermove", record);
target.addEventListener("mousemove", record);
target.addEventListener("pointerdown", record);
target.addEventListener("mousedown", record);
target.addEventListener("pointerup", record);
target.addEventListener("mouseup", record);
target.addEventListener("click", record);
</script></body></html>
""",
        encoding="utf-8",
    )

    toy = None
    result = {
        "status": "FAIL",
        "binary": str(binary),
        "binary_sha256": digest(binary),
        "fixture": str(fixture),
        "fixture_sha256": hashlib.sha256(fixture.read_bytes()).hexdigest(),
        "runner_environment": os.environ.get("RUNNER_ENVIRONMENT"),
        "scope": "sandboxed renderer; real Win32 pointer input; trusted local file fixture; no IME claim",
        "checks": [],
    }
    try:
        toy = WindowsToy(binary, fixture.as_uri(), output / "browser", sandboxed=True)
        result["capabilities"] = toy.capabilities
        if not toy.capabilities.get("sandboxed_renderer"):
            raise RuntimeError("adapter did not launch --sandboxed-renderer")

        wait_for(lambda: toy.title().startswith("PointerFixture"), "initial sandboxed page title")

        # Move to the button. This must traverse the actual Window -> Broker ->
        # Renderer IPC path, not a direct DOM or test-only Worker call.
        toy.move(40, 30)
        hovered_title = wait_for(
            lambda: (title if (title := toy.title()).startswith("PointerFixture|") else None),
            "pointer hover DOM events",
        )
        hover_shot = output / "hover.png"
        toy.screenshot(hover_shot)
        with Image.open(hover_shot) as frame:
            hover_rgb = frame.convert("RGB").getpixel((40, 68 + 30))
        result["hover"] = {
            "title": hovered_title,
            "pixel_rgb": list(hover_rgb),
            "screenshot": str(hover_shot),
            "screenshot_sha256": digest(hover_shot),
        }
        if hover_rgb != (0, 0, 255):
            raise RuntimeError(f":hover pixel mismatch: expected blue, got {hover_rgb}")
        result["checks"].append("pointermove/over/enter and :hover paint")

        toy.mouse_down(40, 30)
        time.sleep(0.2)
        active_shot = output / "active.png"
        toy.screenshot(active_shot)
        with Image.open(active_shot) as frame:
            active_rgb = frame.convert("RGB").getpixel((40, 68 + 30))
        result["active"] = {
            "pixel_rgb": list(active_rgb),
            "screenshot": str(active_shot),
            "screenshot_sha256": digest(active_shot),
        }
        if active_rgb != (0, 170, 0):
            raise RuntimeError(f":active pixel mismatch: expected green, got {active_rgb}")
        result["checks"].append("trusted Win32 mouse-down and :active paint")

        toy.mouse_up(40, 30)
        final_title = wait_for(
            lambda: (title if "click:0:0:" in (title := toy.title()) else None),
            "pointerup/mouseup/click DOM events",
        )
        result["final_title"] = final_title
        event_log = final_title.split("|", 1)[1].split(",") if "|" in final_title else []
        result["events"] = event_log
        expected_order = [
            "pointerover", "mouseover", "pointerenter", "mouseenter",
            "pointermove", "mousemove", "pointerdown", "mousedown",
            "pointerup", "mouseup", "click",
        ]
        observed_types = [item.split(":", 1)[0] for item in event_log]
        positions = []
        for event_type in expected_order:
            if event_type not in observed_types:
                raise RuntimeError(f"missing DOM event {event_type}: {observed_types}")
            positions.append(observed_types.index(event_type))
        if positions != sorted(positions):
            raise RuntimeError(f"pointer/mouse event order mismatch: {observed_types}")
        if "pointerdown:0:1:40:30:1:mouse:true:0.5" not in event_log:
            raise RuntimeError(f"pointerdown fields mismatch: {event_log}")
        if "pointerup:0:0:40:30:1:mouse:true:0" not in event_log:
            raise RuntimeError(f"pointerup fields mismatch: {event_log}")
        result["checks"].append("pointer/mouse compatibility event order and coordinates")
        result["status"] = "PASS"
    except Exception as error:
        result["error"] = repr(error)
        raise
    finally:
        if toy is not None:
            toy.close()
            result["actions"] = toy.actions
        (output / "receipt.json").write_text(
            json.dumps(result, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )

    print(json.dumps({"status": result["status"], "receipt": str(output / "receipt.json"),
                      "checks": result["checks"]}, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
