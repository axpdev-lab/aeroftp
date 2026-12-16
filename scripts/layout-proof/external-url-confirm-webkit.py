#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)

# WebKitGTK leg of the ExternalUrlConfirm layout proof: keyboard scrolling of
# the long destination in the engine the Linux app runs on (WebKit2 4.1, the
# webview Tauri uses). Started by external-url-confirm.mjs on a private Xvfb;
# not meant to run on a desktop session.
#
#   python3 -I external-url-confirm-webkit.py <harness url> '<viewports json>'
#
# For each viewport it loads the harness in a WebKitWebView, focuses the
# dialog's first control (the X), and drives real GDK key events through
# GTK's own dispatcher (Tab, PageDown, End), the path a keyboard press takes
# into WebKit. It asserts that Tab reaches the destination region, PageDown
# scrolls it and End reaches its end. A negative control removes the region's
# tabindex and requires the same Tab to skip it and PageDown to leave it
# unscrolled, proving the check can fail. One JSON line on stdout.

import json
import sys

import gi

gi.require_version('Gtk', '3.0')
gi.require_version('Gdk', '3.0')
gi.require_version('WebKit2', '4.1')
from gi.repository import Gdk, GLib, Gtk, WebKit2  # noqa: E402

URL = sys.argv[1]
VIEWPORTS = json.loads(sys.argv[2])
DEADLINE_MS = 60_000

STATE = """(() => {
    const d = document.querySelector('[data-external-url-destination]');
    const a = document.activeElement;
    const last = d && d.querySelector('dl dd:last-of-type');
    return {
        viewport: [window.innerWidth, window.innerHeight],
        focusedDestination: !!d && a === d,
        focused: a ? (a.getAttribute('aria-label') || a.textContent.trim().slice(0, 20) || a.tagName) : null,
        scrollTop: d ? Math.round(d.scrollTop) : null,
        maxScroll: d ? d.scrollHeight - d.clientHeight : null,
        lastRowVisible: !!last && last.getBoundingClientRect().bottom <= d.getBoundingClientRect().bottom + 0.5,
    };
})()"""
READY = """!!document.querySelector('[data-external-url-actions] button') && document.fonts.status === 'loaded'"""
FOCUS_FIRST = """(() => { document.querySelector('[data-external-url-panel] button').focus(); return true; })()"""
DROP_TABINDEX = """(() => {
    const d = document.querySelector('[data-external-url-destination]');
    d.removeAttribute('tabindex'); d.scrollTop = 0; return true;
})()"""

results = []
failure = None


def run(steps):
    """Drive a generator of ('js', code) / ('key', keyval) / ('sleep', ms)
    steps on the GTK main loop, sending each step's result back in."""
    def advance(value=None):
        global failure
        try:
            kind, arg = steps.send(value)
        except StopIteration:
            Gtk.main_quit()
            return
        except Exception as err:  # noqa: BLE001 - reported as the harness error
            failure = f'{type(err).__name__}: {err}'
            Gtk.main_quit()
            return
        try:
            dispatch(kind, arg, advance)
        except Exception as err:  # noqa: BLE001
            failure = f'{type(err).__name__}: {err}'
            Gtk.main_quit()
    advance()


def dispatch(kind, arg, advance):
    """Starts one step; its completion calls `advance` with the result."""
    if kind == 'js':
        def done(view, res):
            global failure
            try:
                advance(json.loads(view.evaluate_javascript_finish(res).to_json(0)))
            except Exception as err:  # noqa: BLE001
                failure = f'javascript failed: {err}'
                Gtk.main_quit()
        arg[0].evaluate_javascript(arg[1], -1, None, None, None, done)
    elif kind == 'key':
        press(*arg)
        GLib.idle_add(lambda: advance() and False)
    elif kind == 'sleep':
        GLib.timeout_add(arg, lambda: advance() and False)
    elif kind == 'load':
        view, url = arg

        def loaded(_view, event):
            if event == WebKit2.LoadEvent.FINISHED:
                view.disconnect(handler)
                advance()
        handler = view.connect('load-changed', loaded)
        view.load_uri(url)
    else:
        raise ValueError(f'unknown step {kind}')


def press(view, keyval):
    """A key press and release through GTK's dispatcher, as a keyboard sends it."""
    display = Gdk.Display.get_default()
    keyboard = display.get_default_seat().get_keyboard()
    found, keys = Gdk.Keymap.get_for_display(display).get_entries_for_keyval(keyval)
    if not found:
        raise RuntimeError(f'no keycode for keyval {keyval}')
    for event_type in (Gdk.EventType.KEY_PRESS, Gdk.EventType.KEY_RELEASE):
        event = Gdk.Event.new(event_type)
        event.key.window = view.get_window()
        event.key.send_event = False
        event.key.time = Gtk.get_current_event_time()
        event.key.keyval = keyval
        event.key.hardware_keycode = keys[0].keycode
        event.set_device(keyboard)
        Gtk.main_do_event(event)


def settled_scroll(view):
    """Polls until the destination's scrollTop holds still (smooth scrolling)."""
    previous = None
    for _ in range(40):
        yield ('sleep', 100)
        state = yield ('js', (view, STATE))
        if previous is not None and state['scrollTop'] == previous['scrollTop']:
            return state
        previous = state
    return previous


def proof():
    for width, height in VIEWPORTS:
        window = Gtk.Window()
        window.set_default_size(width, height)
        view = WebKit2.WebView()
        window.add(view)
        window.show_all()
        view.grab_focus()
        yield ('load', (view, URL))
        for _ in range(300):
            if (yield ('js', (view, READY))):
                break
            yield ('sleep', 100)
        else:
            raise RuntimeError('harness did not render')
        fail = []

        yield ('js', (view, FOCUS_FIRST))
        start = yield ('js', (view, STATE))
        yield ('key', (view, Gdk.KEY_Tab))
        after_tab = yield from settled_scroll(view)
        if not after_tab['focusedDestination']:
            fail.append(f"Tab from the first control reached {after_tab['focused']!r}, not the destination")
        if not after_tab['maxScroll'] > 0:
            fail.append('destination does not overflow')
        yield ('key', (view, Gdk.KEY_Page_Down))
        after_page_down = yield from settled_scroll(view)
        if not after_page_down['scrollTop'] > after_tab['scrollTop']:
            fail.append('PageDown did not scroll the destination')
        yield ('key', (view, Gdk.KEY_End))
        after_end = yield from settled_scroll(view)
        if after_end['scrollTop'] < after_end['maxScroll'] - 1:
            fail.append('End did not reach the end of the destination')
        if not after_end['lastRowVisible']:
            fail.append('last destination row not visible after End')

        # Negative control: without the tabindex the same keys must fail.
        yield ('js', (view, DROP_TABINDEX))
        yield ('js', (view, FOCUS_FIRST))
        yield ('key', (view, Gdk.KEY_Tab))
        neg_tab = yield from settled_scroll(view)
        yield ('key', (view, Gdk.KEY_Page_Down))
        neg_page_down = yield from settled_scroll(view)
        negative_detected = not neg_tab['focusedDestination'] and neg_page_down['scrollTop'] == 0

        ok = not fail and negative_detected
        results.append({
            'viewport': f'{width}x{height}', 'ok': ok, 'innerSize': start['viewport'],
            'keyboard': {
                'startFocus': start['focused'], 'tabFocusedDestination': after_tab['focusedDestination'],
                'scrollTopAfterTab': after_tab['scrollTop'], 'scrollTopAfterPageDown': after_page_down['scrollTop'],
                'scrollTopAfterEnd': after_end['scrollTop'], 'maxScroll': after_end['maxScroll'],
                'lastRowVisibleAfterEnd': after_end['lastRowVisible'],
            },
            'negativeControlWithoutTabIndex': {
                'detected': negative_detected, 'tabReached': neg_tab['focused'],
                'scrollTopAfterPageDown': neg_page_down['scrollTop'],
            },
            'fail': fail,
        })
        window.destroy()


GLib.timeout_add(DEADLINE_MS, lambda: (globals().__setitem__('failure', f'deadline of {DEADLINE_MS} ms reached'), Gtk.main_quit()))
run(proof())
Gtk.main()

version = f'WebKitGTK {WebKit2.get_major_version()}.{WebKit2.get_minor_version()}.{WebKit2.get_micro_version()}'
print(json.dumps({'engine': version, 'ok': failure is None and bool(results) and all(r['ok'] for r in results),
                  'error': failure, 'viewports': results}))
sys.exit(0 if failure is None else 2)
