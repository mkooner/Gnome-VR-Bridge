// SPDX-License-Identifier: GPL-3.0-only
#!/usr/bin/gjs
//
// VR Bridge — standalone laser calibration & tuning app.
//
// WHY: the offset / hide-cursor / calibrate controls used to be GNOME Shell
// panel-menu items. A PopupMenuItem CLOSES the menu the instant it is
// activated, so a slider you must drag, or a calibration you must watch, is
// unusable there — it vanishes under your hand. This is a persistent standalone
// GTK4 window (run with `gjs`), so the controls stay open while you use them.
// Offset scales move with MOUSE (drag) or KEYBOARD (focus + arrows = 1 px,
// PageUp/Down = 20 px, Home/End = min/max).
//
// It talks to the bridge through the SAME files the Shell extension uses — no
// daemon/forwarder protocol changes:
//   $XDG_RUNTIME_DIR/gnome-vr-bridge/laser-control.json  (live; the forwarder
//       re-reads it every 200 ms) {offset_x, offset_y, hide_vr_cursor, calibrate}
//   $XDG_RUNTIME_DIR/gnome-vr-bridge/calibration-status.json {state, detail}
//   ~/.config/gnome-vr-bridge/laser-control.json  (durable mirror; the
//       extension seeds the runtime dir from it on login)
//
imports.gi.versions.Gtk = '4.0';
const { Gtk, Gio, GLib, GObject } = imports.gi;

const APP_ID = 'io.github.gnomevrbridge.Calibrate';
const SUBDIR = 'gnome-vr-bridge';
const OFFSET_MIN = -800;
const OFFSET_MAX = 800;

// ---------------------------------------------------------------- file helpers
// ASCII-safe JSON I/O, identical to extension.js (replace_contents/load_contents).

function runtimePath(name) {
    const d = GLib.get_user_runtime_dir();
    return d ? GLib.build_filenamev([d, SUBDIR, name]) : null;
}
function configPath(name) {
    const d = GLib.get_user_config_dir();
    return d ? GLib.build_filenamev([d, SUBDIR, name]) : null;
}
function readJson(path) {
    if (!path)
        return null;
    try {
        const [ok, bytes] = Gio.File.new_for_path(path).load_contents(null);
        if (!ok || !bytes)
            return null;
        // UTF-8 decode (the forwarder's status details carry em-dashes).
        return JSON.parse(new TextDecoder('utf-8').decode(bytes));
    } catch (e) {
        return null;
    }
}
function writeJson(path, obj) {
    if (!path)
        return false;
    try {
        const file = Gio.File.new_for_path(path);
        const parent = file.get_parent();
        if (parent && !parent.query_exists(null))
            parent.make_directory_with_parents(null);
        const data = JSON.stringify(obj);
        const bytes = new Uint8Array(data.length);
        for (let i = 0; i < data.length; i++)
            bytes[i] = data.charCodeAt(i);
        file.replace_contents(bytes, null, false,
            Gio.FileCreateFlags.REPLACE_DESTINATION, null);
        return true;
    } catch (e) {
        return false;
    }
}

// ---------------------------------------------------------------- window
// GObject.registerClass is REQUIRED to subclass GTK4 widgets in GJS: a bare
// ES6 `class extends Gtk.ApplicationWindow` fails to construct ("Tried to
// construct an object without a GType"). Properties go to `new`, and custom
// init runs in vfunc_constructed once the GObject is built.
var CalibrateWindow = GObject.registerClass(
class CalibrateWindow extends Gtk.ApplicationWindow {
    vfunc_constructed() {
        super.vfunc_constructed();
        this.set_title('VR Bridge — Laser Calibration');
        this.set_default_size(480, 560);
        this._app = this.application;
        this._offset = { x: 0, y: 0 };
        this._hide = false;
        this._calibrate = false;   // the request flag we own; false unless starting
        this._calibrating = false; // a calibration run is in flight
        this._pollSource = 0;
        this._writeDebounce = 0;
        this._build();
        this._load();
    }

    _header(text) {
        const l = new Gtk.Label({ label: text, xalign: 0, hexpand: true });
        l.add_css_class('title-2');
        return l;
    }
    _desc(text) {
        const l = new Gtk.Label({ label: text, xalign: 0, wrap: true, hexpand: true });
        l.add_css_class('dim-label');
        l.set_margin_bottom(6);
        return l;
    }

    // One offset row: axis label + scale + live value readout.
    _offsetRow(axis, get, set) {
        const row = new Gtk.Box({ orientation: Gtk.Orientation.HORIZONTAL, spacing: 10 });
        const lbl = new Gtk.Label({ label: axis, width_chars: 2, xalign: 1 });
        const adj = new Gtk.Adjustment({
            lower: OFFSET_MIN, upper: OFFSET_MAX,
            step_increment: 1, page_increment: 20, value: get(),
        });
        const scale = new Gtk.Scale({
            orientation: Gtk.Orientation.HORIZONTAL,
            adjustment: adj, draw_value: false, hexpand: true,
        });
        scale.set_margin_top(4);
        scale.set_margin_bottom(4);
        const val = new Gtk.Label({ label: '', width_chars: 7, xalign: 1 });
        val.add_css_class('monospace');
        const show = () => { val.set_text((get() >= 0 ? '+' : '') + get().toFixed(1)); };
        scale.connect('value-changed', () => { set(scale.get_value()); show(); this._scheduleWrite(); });
        show();
        row.append(lbl); row.append(scale); row.append(val);
        return { row, scale, adj, show };
    }

    _build() {
        const root = new Gtk.Box({
            orientation: Gtk.Orientation.VERTICAL, spacing: 4,
            marginTop: 18, marginBottom: 18, marginStart: 18, marginEnd: 18,
        });

        // ---- laser offset ----
        root.append(this._header('Laser offset'));
        root.append(this._desc('Nudge the GNOME cursor relative to the VR laser ' +
            '(fine-tune). Drag, or focus a slider and use the arrow keys.'));
        this._xRow = this._offsetRow('X', () => this._offset.x, v => { this._offset.x = v; });
        this._yRow = this._offsetRow('Y', () => this._offset.y, v => { this._offset.y = v; });
        root.append(this._xRow.row);
        root.append(this._yRow.row);
        const reset = new Gtk.Button({ label: 'Reset offsets', halign: Gtk.Align.START });
        reset.connect('clicked', () => this._resetOffsets());
        root.append(reset);

        // ---- calibration ----
        root.append(this._header('Calibration'));
        root.append(this._desc('Parks the GNOME arrow; you land the VR laser on it. ' +
            'Needs an active VR session (the forwarder does the mapping).'));
        this._calibBtn = new Gtk.Button({ label: 'Calibrate laser ↔ cursor' });
        this._calibBtn.connect('clicked', () => this._startCalibration());
        root.append(this._calibBtn);
        this._calibStatus = new Gtk.Label({ label: '', xalign: 0, wrap: true });
        this._calibStatus.add_css_class('dim-label');
        this._calibStatus.set_margin_top(6);
        root.append(this._calibStatus);

        // ---- hide VR cursor ----
        root.append(this._header('VR cursor'));
        const hideRow = new Gtk.Box({ orientation: Gtk.Orientation.HORIZONTAL, spacing: 10 });
        const hideLbl = new Gtk.Label({ label: 'Hide VR cursor', xalign: 0, hexpand: true });
        this._hideSwitch = new Gtk.Switch({ valign: Gtk.Align.CENTER });
        this._hideSwitch.connect('notify::active', () => this._onHideToggle());
        hideRow.append(hideLbl);
        hideRow.append(this._hideSwitch);
        root.append(hideRow);

        this.set_child(root);

        // Closing the window must not orphan the process: flush any debounced
        // edit, stop calibration polling, and quit the app.
        this.connect('close-request', () => {
            this._stopCalibrationPoll();
            if (this._writeDebounce) {
                GLib.source_remove(this._writeDebounce);
                this._writeDebounce = 0;
                this._writeControl();
            }
            if (this._app)
                this._app.quit();
            return false;
        });
    }

    // ---- state I/O ----
    // Read the live control file (fall back to the durable mirror so the app
    // shows the right values even before the runtime dir is seeded).
    _load() {
        const obj = readJson(runtimePath('laser-control.json')) ||
                    readJson(configPath('laser-control.json'));
        if (obj) {
            this._offset.x = Number(obj.offset_x) || 0;
            this._offset.y = Number(obj.offset_y) || 0;
            this._hide = Boolean(obj.hide_vr_cursor);
            // `calibrate` is a transient request edge, not a persisted state —
            // never resume it on load.
        }
        this._xRow.adj.set_value(this._offset.x);
        this._yRow.adj.set_value(this._offset.y);
        this._xRow.show();
        this._yRow.show();
        this._hideSwitch.set_active(this._hide);
    }

    // Write the full control object to BOTH the live runtime dir (the forwarder
    // reads it every 200 ms) and the durable ~/.config mirror (survives reboot;
    // the extension seeds the runtime dir from it on login).
    _writeControl() {
        const data = {
            offset_x: this._offset.x,
            offset_y: this._offset.y,
            hide_vr_cursor: this._hide,
            calibrate: this._calibrate,
        };
        const body = JSON.stringify(data);
        writeJson(runtimePath('laser-control.json'), data);
        writeJson(configPath('laser-control.json'), data);
        return body;
    }

    // Debounce file writes during a drag (~12/s) instead of one per pixel.
    _scheduleWrite() {
        if (this._writeDebounce)
            GLib.source_remove(this._writeDebounce);
        this._writeDebounce = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 80, () => {
            this._writeDebounce = 0;
            this._writeControl();
            return GLib.SOURCE_REMOVE;
        });
    }

    _resetOffsets() {
        this._offset.x = 0;
        this._offset.y = 0;
        this._xRow.adj.set_value(0);
        this._yRow.adj.set_value(0);
        this._xRow.show();
        this._yRow.show();
        this._scheduleWrite();
    }

    _onHideToggle() {
        this._hide = this._hideSwitch.get_active();
        this._scheduleWrite();
    }

    // ---- calibration ----
    // Request flow (same as the extension had): set calibrate:true -> the
    // forwarder acts on the false->true edge, parks the arrow, and writes
    // calibration-status.json as it goes. We overwrite any STALE status with
    // "starting" first so a previous run's "done" can't be misread as new.
    _startCalibration() {
        if (this._calibrating)
            return;
        this._calibrating = true;
        this._calibrate = true;
        this._writeControl();
        writeJson(runtimePath('calibration-status.json'),
            { state: 'starting', detail: 'Waiting for the forwarder...' });
        this._calibBtn.set_sensitive(false);
        this._calibStatus.set_label('Starting calibration... (needs an active VR session)');
        this._stopCalibrationPoll();
        this._pollSource = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 400,
            () => this._pollCalibStatus());
    }

    _pollCalibStatus() {
        const st = readJson(runtimePath('calibration-status.json'));
        const state = st ? (st.state || '') : '';
        const detail = st ? (st.detail || '') : '';
        if (state === 'done') {
            // The forwarder wrote the fitted map to the runtime dir only;
            // mirror it into ~/.config so it survives a reboot (the extension
            // seeds the runtime dir back from there on next login).
            this._mirrorCalibration();
            this._calibStatus.set_label('Done — the GNOME arrow now sits on the VR laser.');
            this._finishCalibration();
            return GLib.SOURCE_REMOVE;
        }
        if (state === 'failed') {
            this._calibStatus.set_label('Failed — ' + (detail || 'no plausible fit') +
                '. Hold steadier on the arrow and retry.');
            this._finishCalibration();
            return GLib.SOURCE_REMOVE;
        }
        if (state === 'starting' || state === '')
            this._calibStatus.set_label('Waiting for the forwarder... (needs an active VR session)');
        else
            this._calibStatus.set_label(detail || ('Calibrating (' + state + ')...'));
        return GLib.SOURCE_CONTINUE;
    }

    _finishCalibration() {
        this._calibrating = false;
        this._calibrate = false;   // reset the edge so the next run re-triggers
        this._writeControl();
        this._calibBtn.set_sensitive(true);
        this._stopCalibrationPoll();
    }

    // Copy the forwarder's runtime calibration into the durable config dir.
    // Non-fatal if it fails (the live copy still works this session).
    _mirrorCalibration() {
        const src = runtimePath('laser-calibration.json');
        const dst = configPath('laser-calibration.json');
        if (!src || !dst)
            return;
        const obj = readJson(src);
        if (obj)
            writeJson(dst, obj);
    }

    _stopCalibrationPoll() {
        if (this._pollSource) {
            GLib.source_remove(this._pollSource);
            this._pollSource = 0;
        }
    }
});

// ---------------------------------------------------------------- application
var CalibrateApp = GObject.registerClass(class CalibrateApp extends Gtk.Application {
    vfunc_activate() {
        super.vfunc_activate();
        if (GLib.getenv('GVRB_SELFTEST'))
            return; // headless self-test builds the window in startup; never present
        if (!this._window)
            this._window = new CalibrateWindow({ application: this });
        this._window.present();
    }
});

const app = new CalibrateApp({ application_id: APP_ID, flags: Gio.ApplicationFlags.FLAGS_NONE });
// Headless self-test (GVRB_SELFTEST=1): construct the window — exercising
// _build, _load and the file I/O — report the loaded state, and exit without
// presenting or entering a visible main loop. Used by tests/ to prove the app
// runs without a display server interaction.
if (GLib.getenv('GVRB_SELFTEST')) {
    app.connect('startup', () => {
        const w = new CalibrateWindow({ application: app });
        print('SELFTEST OK offsets=' + JSON.stringify(w._offset) +
              ' hide=' + w._hide + ' calib=' + w._calibrate);
        app.quit();
    });
}
app.run(null);
