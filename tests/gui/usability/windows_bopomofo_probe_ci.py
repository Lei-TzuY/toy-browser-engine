#!/usr/bin/env python3
"""Controlled real Microsoft Bopomofo IME probe on an isolated GitHub-hosted Windows runner.

Never uses Unicode SendInput (VK_PACKET), clipboard paste, or synthetic WM_IME messages
to fake Bopomofo composition. Fails closed outside Lei-TzuY/toy-browser-engine's
hosted Windows runner.
"""
from __future__ import annotations

import argparse
import ctypes as c
from ctypes import wintypes as w
import http.server
import json
import os
from pathlib import Path
import sys
import threading
import time
import traceback

from native_support import WindowsToy


WORKBENCH_HTML = """<!doctype html>
<html lang="zh-Hant">
<head>
  <meta charset="utf-8">
  <title>IME|Value=|Events=0|Pwd=|PwdEv=0|Area=|AreaEv=0</title>
  <style>
    html, body { margin: 0; padding: 12px; background: #ffffff; color: #111111; font-size: 18px; }
    input, textarea { display: block; width: 420px; height: 42px; font-size: 18px; margin-bottom: 12px; }
    textarea { height: 70px; }
  </style>
</head>
<body>
  <input id="q" type="text">
  <textarea id="area"></textarea>
  <input id="pwd" type="password">
  <script>
    var q = document.getElementById("q");
    var area = document.getElementById("area");
    var pwd = document.getElementById("pwd");
    var qEv = 0, areaEv = 0, pwdEv = 0;
    function sync() {
      document.title = "IME|Value=" + q.value + "|Events=" + qEv
        + "|Pwd=" + pwd.value + "|PwdEv=" + pwdEv
        + "|Area=" + area.value + "|AreaEv=" + areaEv;
    }
    q.addEventListener("input", function() { qEv += 1; sync(); });
    area.addEventListener("input", function() { areaEv += 1; sync(); });
    pwd.addEventListener("input", function() { pwdEv += 1; sync(); });
  </script>
</body>
</html>
"""


def assert_hosted() -> None:
    for name, expected in [
        ("GITHUB_ACTIONS", "true"),
        ("RUNNER_ENVIRONMENT", "github-hosted"),
        ("GITHUB_REPOSITORY", "Lei-TzuY/toy-browser-engine"),
    ]:
        if os.environ.get(name) != expected:
            raise RuntimeError("REFUSE_NON_HOSTED_ENV:" + name)


class LoopbackServer:
    def __init__(self) -> None:
        self.base = ""
        self._httpd = None
        self._thread = None

    def start(self) -> str:
        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                body = WORKBENCH_HTML.encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        self._httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.base = f"http://127.0.0.1:{self._httpd.server_port}"
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)
        self._thread.start()
        return self.base

    def close(self) -> None:
        if self._httpd:
            self._httpd.shutdown()
            self._httpd.server_close()


def inventory_layouts() -> list[dict[str, object]]:
    user = c.WinDLL("user32", use_last_error=True)
    imm = c.WinDLL("imm32", use_last_error=True)
    user.GetKeyboardLayoutList.argtypes = [c.c_int, c.POINTER(w.HANDLE)]
    user.GetKeyboardLayoutList.restype = c.c_int
    imm.ImmIsIME.argtypes = [w.HANDLE]
    imm.ImmIsIME.restype = w.BOOL
    imm.ImmGetDescriptionW.argtypes = [w.HANDLE, w.LPWSTR, w.UINT]
    imm.ImmGetDescriptionW.restype = w.UINT
    n = user.GetKeyboardLayoutList(0, None)
    arr = (w.HANDLE * n)() if n else None
    count = user.GetKeyboardLayoutList(n, arr) if arr else 0
    out = []
    for hkl in list(arr or [])[:count]:
        desc = c.create_unicode_buffer(256)
        imm.ImmGetDescriptionW(hkl, desc, len(desc))
        val = int(hkl)
        out.append({
            "hkl": hex(val & 0xFFFFFFFFFFFFFFFF),
            "language_id": f"{val & 0xFFFF:04x}",
            "is_imm_ime": bool(imm.ImmIsIME(hkl)),
            "imm_description": desc.value,
        })
    return out


def send_oem2_slash(driver: WindowsToy) -> None:
    driver._send(0xBF)
    time.sleep(0.08)
    driver._send(0xBF, False)
    time.sleep(0.15)


def probe_running_ime_windows() -> list[dict[str, object]]:
    """Inspect visible IME/Candidate/UI host windows owned by CTF/MSIME."""
    user = c.WinDLL("user32", use_last_error=True)
    results: list[dict[str, object]] = []
    cb_type = c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
    user.GetClassNameW.argtypes = [w.HWND, w.LPWSTR, c.c_int]
    user.GetWindowTextW.argtypes = [w.HWND, w.LPWSTR, c.c_int]
    user.IsWindowVisible.argtypes = [w.HWND]
    user.IsWindowVisible.restype = w.BOOL
    user.GetWindowRect.argtypes = [w.HWND, c.POINTER(w.RECT)]

    @cb_type
    def enum_cb(hwnd, _lp):
        if not user.IsWindowVisible(hwnd):
            return True
        cls = c.create_unicode_buffer(256)
        txt = c.create_unicode_buffer(256)
        user.GetClassNameW(hwnd, cls, len(cls))
        user.GetWindowTextW(hwnd, txt, len(txt))
        cname = cls.value
        if any(k in cname for k in ("IME", "MSCTF", "Candidate", "Popup", "UIHost", "TouchKeyboard")):
            r = w.RECT()
            user.GetWindowRect(hwnd, c.byref(r))
            results.append({
                "hwnd": hex(hwnd),
                "class": cname,
                "text": txt.value,
                "rect": [r.left, r.top, r.right, r.bottom],
            })
        return True

    user.EnumWindows(enum_cb, 0)
    return results


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()

    assert_hosted()
    out = args.output.resolve()
    out.mkdir(parents=True, exist_ok=True)

    user = c.WinDLL("user32", use_last_error=True)
    imm = c.WinDLL("imm32", use_last_error=True)
    user.LoadKeyboardLayoutW.argtypes = [w.LPCWSTR, w.UINT]
    user.LoadKeyboardLayoutW.restype = w.HANDLE
    imm.ImmIsIME.argtypes = [w.HANDLE]
    imm.ImmIsIME.restype = w.BOOL

    layouts_before = inventory_layouts()
    loaded_0404 = user.LoadKeyboardLayoutW("00000404", 0x00000001)
    loaded_0404_err = 0 if loaded_0404 else c.get_last_error()
    layouts_after = inventory_layouts()
    has_zh_tw = any(x["language_id"] == "0404" for x in layouts_after)
    has_bopomofo_desc = any(
        "bopomofo" in str(x["imm_description"]).lower() or "注音" in str(x["imm_description"])
        for x in layouts_after
    )

    report: dict[str, object] = {
        "schema": "m2r6-hosted-bopomofo-probe-v2",
        "os_version": str(sys.getwindowsversion()),
        "layouts_before": layouts_before,
        "load_00000404_hkl": hex(int(loaded_0404) & 0xFFFFFFFFFFFFFFFF) if loaded_0404 else None,
        "load_00000404_err": loaded_0404_err,
        "load_00000404_imm_is_ime": bool(imm.ImmIsIME(loaded_0404)) if loaded_0404 else False,
        "layouts_after": layouts_after,
        "has_zh_tw": has_zh_tw,
        "has_bopomofo_desc": has_bopomofo_desc,
        "checks": {},
        "status": "BLOCKED",
        "reason": "",
    }

    if not has_zh_tw:
        report["status"] = "BLOCKED"
        report["reason"] = "HOSTED_WINDOWS_BOPOMOFO_UNAVAILABLE:zh-TW HKL 0404 not present even after LoadKeyboardLayoutW('00000404')"
        (out / "probe.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        print(json.dumps(report, ensure_ascii=False))
        return 0

    server = LoopbackServer()
    base = server.start()
    driver = None
    try:
        driver = WindowsToy(args.binary, base + "/", out / "gui")
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not driver.title().startswith("IME|"):
            time.sleep(0.05)

        hkl_0404 = int(
            next(x["hkl"] for x in layouts_after if x["language_id"] == "0404"),
            16,
        )
        # Switch own HWND layout using integer HKL (matches native_support.set_layout).
        driver.user.PostMessageW(driver.hwnd, 0x0050, 0, hkl_0404)
        wait_until = time.monotonic() + 1.5
        while time.monotonic() < wait_until and (driver.layout() & 0xFFFF) != 0x0404:
            time.sleep(0.05)
        if (driver.layout() & 0xFFFF) != 0x0404:
            driver.user.PostMessageW(driver.hwnd, 0x0050, 1, hkl_0404)
            wait_until = time.monotonic() + 1.5
            while time.monotonic() < wait_until and (driver.layout() & 0xFFFF) != 0x0404:
                time.sleep(0.05)

        active_layout = driver.layout()
        report["window_active_layout_after_request"] = hex(active_layout)
        report["window_active_layout_imm_is_ime"] = bool(imm.ImmIsIME(w.HANDLE(active_layout)))

        if (active_layout & 0xFFFF) != 0x0404:
            report["status"] = "BLOCKED"
            report["reason"] = (
                f"HOSTED_WINDOWS_BOPOMOFO_UNAVAILABLE:HWND layout remained {hex(active_layout)} "
                f"after WM_INPUTLANGCHANGEREQUEST({hex(hkl_0404)})"
            )
            return 0

        # Click #q and send physical scan-code '5' (top-row 5 = Bopomofo 'ㄓ')
        driver.click(60, 26)
        driver.key("5")
        time.sleep(0.25)
        driver.screenshot(out / "step1_after_stroke_5.png")
        t1 = driver.title()
        report["after_first_stroke_title"] = t1

        # If Bopomofo started in alphanumeric mode, try Shift toggle once on clean state
        if "Value=5|" in t1:
            driver.key("Backspace")
            time.sleep(0.1)
            driver.key("Shift")
            time.sleep(0.25)
            driver.key("5")
            time.sleep(0.25)
            driver.screenshot(out / "step1b_after_shift_and_5.png")
            t1 = driver.title()
            report["after_shift_stroke_5_title"] = t1

        if not t1.startswith("IME|Value=|Events=0|"):
            report["status"] = "BLOCKED"
            report["reason"] = (
                f"HOSTED_WINDOWS_BOPOMOFO_UNAVAILABLE:physical stroke '5' produced DOM value/input "
                f"instead of IME preedit ({t1})"
            )
            return 0

        # Genuine Microsoft Bopomofo composition active! Run OS IME verification steps.
        checks: dict[str, object] = {}
        checks["preedit_inline_no_dom_leak"] = t1.startswith("IME|Value=|Events=0|")

        # Complete 'ㄓㄨㄥ' ('5', 'j', '/')
        driver.key("j")
        send_oem2_slash(driver)
        driver.screenshot(out / "step2_preedit_zhong.png")
        t_mid = driver.title()
        checks["preedit_zhong_title"] = t_mid
        checks["preedit_zhong_keeps_empty_value"] = t_mid.startswith("IME|Value=|Events=0|")

        # Press Space (first tone) + Down arrow (open candidate list), inspect IME windows
        driver.key("Space")
        time.sleep(0.2)
        driver.key("ArrowDown")
        time.sleep(0.25)
        checks["visible_ime_windows_during_candidate"] = probe_running_ime_windows()
        driver.screenshot(out / "step3_after_space_down_candidate.png")

        # Commit via Enter
        driver.key("Enter")
        time.sleep(0.25)
        driver.screenshot(out / "step4_after_commit_zhong.png")
        t_commit1 = driver.title()
        checks["commit_zhong_dom_title"] = t_commit1

        # Esc cancels preedit without closing window
        driver.key("5")
        time.sleep(0.15)
        driver.key("Escape")
        time.sleep(0.2)
        driver.screenshot(out / "step5_after_esc_cancel.png")
        checks["window_alive_after_ime_esc"] = bool(driver.user.IsWindow(driver.hwnd))
        checks["esc_did_not_commit"] = (driver.title() == t_commit1)

        # Backspace modifies preedit ('5', 'j', 'Backspace', 'm', Space, Enter) -> 'ㄓㄩ' / similar
        driver.key("5")
        driver.key("j")
        driver.key("Backspace")
        driver.key("m")
        driver.key("Space")
        time.sleep(0.15)
        driver.key("Enter")
        time.sleep(0.2)
        checks["after_backspace_edit_title"] = driver.title()

        # Tab switch while composing clears preedit cleanly (tests OS ImmNotifyIME vs app clear)
        driver.key("5")
        time.sleep(0.15)
        t_before_tab = driver.title()
        driver.chord("Control", "t")
        time.sleep(0.25)
        driver.chord("Control", "w")
        time.sleep(0.25)
        driver.screenshot(out / "step6_after_tab_switch.png")
        checks["tab_switch_did_not_leak_preedit"] = (driver.title() == t_before_tab)

        # Check whether OS composition survived tab switch or leaked on next Enter
        driver.key("Enter")
        time.sleep(0.2)
        checks["after_tab_switch_enter_title"] = driver.title()

        # Ctrl+L address bar composition + Esc
        driver.chord("Control", "l")
        driver.key("5")
        time.sleep(0.15)
        driver.screenshot(out / "step7_address_bar_preedit.png")
        driver.key("Escape")
        time.sleep(0.15)
        driver.key("Escape")
        time.sleep(0.15)

        # Textarea commit (click centered inside #area)
        driver.click(60, 95)
        driver.key("5")
        driver.key("j")
        send_oem2_slash(driver)
        driver.key("Space")
        time.sleep(0.15)
        driver.key("Enter")
        time.sleep(0.25)
        checks["textarea_title"] = driver.title()
        driver.screenshot(out / "step8_textarea_commit.png")

        # Password field check (click centered inside #pwd)
        driver.click(60, 170)
        driver.key("5")
        time.sleep(0.15)
        driver.screenshot(out / "step9_password_preedit_suppressed.png")
        driver.key("Escape")
        time.sleep(0.15)
        checks["password_after_esc_title"] = driver.title()

        report["checks"] = checks
        report["status"] = "EXECUTED"
        report["reason"] = "Real Microsoft Bopomofo activated on hosted runner"
    except BaseException as exc:
        report["status"] = "ERROR"
        report["reason"] = repr(exc)
        report["traceback"] = traceback.format_exc()
    finally:
        if driver is not None:
            try:
                driver.close()
            except Exception as exc:
                report["close_error"] = repr(exc)
        server.close()
        (out / "probe.json").write_text(
            json.dumps(report, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        print(json.dumps(report, ensure_ascii=False))

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
