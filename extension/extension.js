// GNOME VR Bridge — GNOME Shell extension (self-contained: UI + daemon supervisor).
//
// The extension is the whole product from the user's perspective:
//   1. It bundles the daemon binary at bin/gnome-vr-bridge (installed by
//      packaging/install.sh — git-ignored, built+stripped from bridge/).
//   2. On enable it ensures a daemon is running: if the status poll answers,
//      it ADOPTS the running daemon (script/manual-started ones are left
//      alone); if not, it SPAWNS the bundled binary.
//   3. While enabled it keeps a daemon alive: the 2 s status poll is the
//      watchdog — unexpected daemon exits trigger a bounded respawn
//      (replaces the old systemd unit's Restart=on-failure).
//   4. It renders status (indicator + menu) and offers Reconnect /
//      Debug-logging actions over D-Bus.
//
// Daemon contract the supervisor relies on (verified, docs/TESTING.md §15):
//   - socket bind refuses a LIVE existing socket and exits with code 3
//     ("another daemon running") → the extension does not respawn on 3
//   - graceful shutdown (SIGTERM / D-Bus Quit) exits with code 0
//   - D-Bus: io.github.gnomevrbridge /io/github/gnomevrbridge,
//     interface io.github.gnomevrbridge.Service1
//
// Robustness rules (the shell must never crash because of this extension):
//   - every async D-Bus/subprocess callback checks `_alive`/`_shuttingDown`
//   - every interaction is wrapped; failures degrade to menu states
//   - on disable: graceful D-Bus Quit, force_exit fallback after 3 s;
//     an ADOPTED (not spawned) daemon is never killed by the extension

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

import { Extension, gettext as _ } from 'resource:///org/gnome/shell/extensions/extension.js';

const BUS_NAME = 'io.github.gnomevrbridge';
const OBJ_PATH = '/io/github/gnomevrbridge';
const IFACE = 'io.github.gnomevrbridge.Service1';
const POLL_SECONDS = 2;

// Supervisor tuning
const BIN_RELPATH = 'bin/gnome-vr-bridge'; // bundled daemon (install.sh)
const RESPAWN_DELAY_MS = 2000;             // pause between respawns
const MAX_RESPAWNS = 5;                    // give up after this many (per enable)
const QUIT_GRACE_MS = 3000;                // Quit → force_exit fallback delay
const EXIT_ALREADY_RUNNING = 3;            // daemon exit code: live socket held

const STATE_CLASSES = ['gvrb-ready', 'gvrb-waiting', 'gvrb-error', 'gvrb-off'];

const ServiceXML = `<node>
  <interface name="${IFACE}">
    <property name="State" type="s" access="read"/>
    <property name="AwaitingApproval" type="b" access="read"/>
    <property name="StatusJson" type="s" access="read"/>
    <property name="DebugLogging" type="b" access="readwrite"/>
    <method name="GetStatus">
      <arg name="json" type="s" direction="out"/>
    </method>
    <method name="Reconnect"/>
    <method name="Quit"/>
  </interface>
</node>`;

// Separate proxy for org.freedesktop.DBus.Properties: makeProxyWrapper only
// wraps the first interface of the XML, and Gio.DBusProxy.call sends with
// the proxy's own interface — so property Get/Set need their own proxy.
const PropsXML = `<node>
  <interface name="org.freedesktop.DBus.Properties">
    <method name="Get">
      <arg type="s" name="interface_name" direction="in"/>
      <arg type="s" name="property_name" direction="in"/>
      <arg type="v" name="value" direction="out"/>
    </method>
    <method name="Set">
      <arg type="s" name="interface_name" direction="in"/>
      <arg type="s" name="property_name" direction="in"/>
      <arg type="v" name="value" direction="in"/>
    </method>
  </interface>
</node>`;

const ServiceProxy = Gio.DBusProxy.makeProxyWrapper(ServiceXML);
const PropsProxy = Gio.DBusProxy.makeProxyWrapper(PropsXML);

// ---- shell-side diagnostics ------------------------------------------------
// This extension is the ONLY component that can see the shell's focus and
// pointer state (the daemon has no shell access; Mutter exposes no public
// D-Bus for either). They are published as a separate session-bus service so
// external tools/tests can verify WHAT has focus and WHERE the pointer is —
// the evidence channel for click-to-activate / focus-transfer tests against
// any user-launched app. Shell-API usage (global.display / global.get_pointer)
// is the documented, unavoidable extension-side dependency for this.
const DIAG_BUS_NAME = 'io.github.gnomevrbridge.Shell';
const DIAG_OBJ_PATH = '/io/github/gnomevrbridge/Shell';
const DIAG_XML = `<node>
  <interface name="io.github.gnomevrbridge.ShellDiagnostics">
    <method name="GetFocusedWindow">
      <arg type="s" name="title" direction="out"/>
      <arg type="s" name="wmClass" direction="out"/>
    </method>
    <method name="GetPointerPosition">
      <arg type="d" name="x" direction="out"/>
      <arg type="d" name="y" direction="out"/>
    </method>
  </interface>
</node>`;
const DIAG_IFACE_INFO = Gio.DBusNodeInfo.new_for_xml(DIAG_XML).interfaces[0];

// register_object_with_closures2 hands every method to one closure with the
// GDBusMethodInvocation as the LAST argument (verified against this GJS).
function diagMethod(...args) {
    const invocation = args[args.length - 1];
    const name = args.find(a => typeof a === 'string' &&
        (a === 'GetFocusedWindow' || a === 'GetPointerPosition'));
    if (name === 'GetFocusedWindow') {
        let title = '', wmClass = '';
        try {
            const w = global.display.get_focus_window();
            if (w) {
                title = w.get_title() || '';
                wmClass = w.get_wm_class() || '';
            }
        } catch (e) {
            title = `error: ${e.message}`;
        }
        invocation.return_value(new GLib.Variant('(ss)', [title, wmClass]));
    } else if (name === 'GetPointerPosition') {
        let x = -1, y = -1;
        try {
            const [px, py] = global.get_pointer();
            x = px; y = py;
        } catch (e) {
            // leave -1: callers can detect "unavailable"
        }
        invocation.return_value(new GLib.Variant('(dd)', [x, y]));
    } else {
        invocation.return_error_literal(Gio.DBusError,
            Gio.DBusError.UNKNOWN_METHOD, 'unknown method');
    }
}
const BridgeIndicator = GObject.registerClass({
    GTypeName: 'GnomeVrBridgeIndicator',
}, class BridgeIndicator extends PanelMenu.Button {
    _init(extension) {
        super._init(0.0, _('GNOME VR Bridge'));

        this._extension = extension;
        this._alive = true;          // false once disabled
        this._shuttingDown = false;  // disable() in progress
        this._running = false;       // daemon reachable & answered
        this._pollInFlight = false;
        this._pollSource = 0;
        this._service = null;
        this._props = null;
        this._debugOn = false;

        // laser dial-in controls — persisted to laser-control.json, read live
        // by the forwarder (offset slides the GNOME pointer onto the laser;
        // hide asks SteamVR to drop its laser splat). Daemon-independent.
        this._laserOffsetX = 0;
        this._laserOffsetY = 0;
        this._hideVrCursor = false;
        // calibration request (transient: true only while the two-anchor flow
        // runs; the forwarder acts on the false→true edge and we reset it on
        // completion so the next calibration re-triggers).
        this._calibrate = false;
        this._calibPollSource = 0;
        this._calibState = '';

        // supervisor state
        this._spawned = false;       // true when WE spawned the daemon
        this._daemonProc = null;     // Gio.Subprocess handle (spawned only)
        this._procExited = true;
        this._respawnCount = 0;
        this._respawnSource = 0;
        this._spawnGaveUp = false;   // exec failed hard (missing binary etc.)

        const iconPath = `${extension.path}/icons/bridge-symbolic.svg`;
        this._icon = new St.Icon({
            gicon: Gio.icon_new_for_string(iconPath),
            icon_size: 16,
            style_class: 'system-status-icon',
        });
        this.add_child(this._icon);
        this._icon.opacity = 90; // dimmed until the first successful poll

        this._buildMenu();
        this._loadLaserControl();
        this._connectProxies();
        this._startDiagnostics();
    }

    // ---- menu ----

    _buildMenu() {
        this._statusItem = new PopupMenu.PopupMenuItem(_('VR Bridge: …'));
        this._detailItem = new PopupMenu.PopupMenuItem('');
        this._detailItem.label.add_style_class_name('gvrb-dim');
        this._vrInputItem = new PopupMenu.PopupMenuItem(_('VR input: …'));
        this._vrInputItem.label.add_style_class_name('gvrb-dim');
        this._devicesItem = new PopupMenu.PopupMenuItem('');
        this._devicesItem.label.add_style_class_name('gvrb-dim');
        this._statsItem = new PopupMenu.PopupMenuItem('');
        this._statsItem.label.add_style_class_name('gvrb-dim');
        this._hintItem = new PopupMenu.PopupMenuItem('');
        this._hintItem.label.add_style_class_name('gvrb-dim');

        this.menu.addMenuItem(this._statusItem);
        this.menu.addMenuItem(this._detailItem);
        this.menu.addMenuItem(this._vrInputItem);
        this.menu.addMenuItem(this._devicesItem);
        this.menu.addMenuItem(this._statsItem);
        this.menu.addMenuItem(this._hintItem);
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        this._debugItem = new PopupMenu.PopupMenuItem(_('Debug logging: …'));
        this._debugItem.connect('activate', () => {
            this._toggleDebug();
        });
        this.menu.addMenuItem(this._debugItem);

        this._reconnectItem = new PopupMenu.PopupMenuItem(_('Reconnect session'));
        this._reconnectItem.connect('activate', () => {
            this._reconnect();
        });
        this.menu.addMenuItem(this._reconnectItem);

        // ---- laser dial-in (offset + hide) ----
        // Written to laser-control.json for the forwarder; independent of the
        // daemon's running state, so these stay live even when it is down.
        this._offsetSub = new PopupMenu.PopupSubMenuMenuItem(_('Laser offset…'));
        this.menu.addMenuItem(this._offsetSub);

        this._offsetLabelItem = new PopupMenu.PopupMenuItem('');
        this._offsetLabelItem.label.add_style_class_name('gvrb-dim');
        this._offsetSub.menu.addMenuItem(this._offsetLabelItem);

        const step = 5;
        const addStep = (txt, fn) => {
            const it = new PopupMenu.PopupMenuItem(txt);
            it.connect('activate', fn);
            this._offsetSub.menu.addMenuItem(it);
        };
        addStep(_('Offset X  −'), () => this._adjustOffset('x', -step));
        addStep(_('Offset X  +'), () => this._adjustOffset('x', step));
        addStep(_('Offset Y  −'), () => this._adjustOffset('y', -step));
        addStep(_('Offset Y  +'), () => this._adjustOffset('y', step));
        addStep(_('Reset offset'), () => this._resetOffset());

        this._hideCursorItem = new PopupMenu.PopupMenuItem(_('Hide VR cursor'));
        this._hideCursorItem.connect('activate', () => this._toggleHideCursor());
        this.menu.addMenuItem(this._hideCursorItem);

        // ---- probe-driven laser↔cursor calibration ----
        // Puts the GNOME arrow on the VR laser's true position: the forwarder
        // parks the arrow, you land the laser on it (twice), and the probe's
        // UV→screen fit takes over. Written as a calibrate request in
        // laser-control.json; progress is read back from calibration-status.
        this._calibItem = new PopupMenu.PopupMenuItem(_('Calibrate laser ↔ cursor…'));
        this._calibItem.connect('activate', () => this._startCalibration());
        this.menu.addMenuItem(this._calibItem);
        this._calibDetailItem = new PopupMenu.PopupMenuItem('');
        this._calibDetailItem.label.add_style_class_name('gvrb-dim');
        this._calibDetailItem.visible = false;
        this.menu.addMenuItem(this._calibDetailItem);

        // refresh the debug state whenever the menu opens (it can change
        // outside the extension, e.g. via busctl)
        this.menu.connectObject('open-state-changed', (menu, isOpen) => {
            if (isOpen && this._alive)
                this._refreshDebugState();
        }, this);

        this._showNotRunning();
    }

    // ---- D-Bus ----

    _connectProxies() {
        this._service = new ServiceProxy(Gio.DBus.session, BUS_NAME, OBJ_PATH,
            (initable, error) => {
                if (!this._alive)
                    return;
                if (error) {
                    this._showNotRunning();
                    return;
                }
                this._startPolling();
            });

        this._props = new PropsProxy(Gio.DBus.session, BUS_NAME, OBJ_PATH,
            (initable, error) => {
                if (!this._alive || error)
                    return;
                this._refreshDebugState();
            });
    }

    _startPolling() {
        if (this._pollSource || !this._alive)
            return;
        this._pollSource = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, POLL_SECONDS,
            () => {
                this._poll();
                return GLib.SOURCE_CONTINUE;
            });
        this._poll();
    }

    async _poll() {
        if (!this._alive || !this._service || this._pollInFlight)
            return;
        this._pollInFlight = true;
        try {
            const [json] = await this._service.GetStatusAsync();
            if (!this._alive)
                return;
            this._onStatus(JSON.parse(json));
        } catch (e) {
            if (!this._alive)
                return;
            // Daemon absent (or unreachable): if we don't own one and
            // haven't given up, spawn the bundled binary. The poll then
            // keeps running and adopts it as soon as it answers.
            if (!this._spawned && !this._shuttingDown && !this._spawnGaveUp)
                this._trySpawnDaemon();
            this._showNotRunning();
        } finally {
            this._pollInFlight = false;
        }
    }

    // ---- daemon supervisor ----

    _trySpawnDaemon() {
        const bin = `${this._extension.path}/${BIN_RELPATH}`;
        let proc;
        try {
            // stdio inherited from the shell → daemon logs land in the journal
            proc = Gio.Subprocess.new([bin], Gio.SubprocessFlags.NONE);
        } catch (e) {
            // Hard failure (missing/unexecutable binary): don't retry in a loop
            this._spawnGaveUp = true;
            global.logError(`gnome-vr-bridge: cannot spawn ${bin}: ${e.message}`);
            this._setStatus(_('VR Bridge'), 'gvrb-error');
            this._icon.opacity = 120;
            this._detailItem.visible = false;
            this._devicesItem.visible = false;
            this._statsItem.visible = false;
            this._hintItem.visible = true;
            this._hintItem.label.set_text(
                _('Bundled daemon missing — reinstall the extension'));
            return;
        }
        this._daemonProc = proc;
        this._spawned = true;
        this._procExited = false;
        this._setStatus(_('Starting daemon…'), 'gvrb-waiting');
        this._icon.opacity = 180;

        // GSubprocess has no 'exit' signal in GJS; wait_async(null, cb) is
        // the blessed wait (verified: callback fires on exit, then
        // get_exit_status() is valid). Do NOT combine with
        // GLib.child_watch_add — it races the subprocess reaping (ECHILD).
        proc.wait_async(null, () => {
            this._procExited = true; // always mark, even mid-shutdown
            if (!this._alive)
                return;
            this._onProcExited(proc);
        });
    }

    _onProcExited(proc) {
        this._procExited = true;
        if (!this._alive || this._shuttingDown)
            return;

        let exitedNormal = false;
        let code = -1;
        try {
            exitedNormal = proc.get_if_exited();
            if (exitedNormal)
                code = proc.get_exit_status();
        } catch (e) {
            // status unavailable — treat as abnormal
        }

        if (exitedNormal && code === EXIT_ALREADY_RUNNING) {
            // Another daemon owns the domain; stop trying to spawn and let
            // the poll adopt it.
            this._spawned = false;
            this._daemonProc = null;
            return;
        }

        this._scheduleRespawn();
    }

    _scheduleRespawn() {
        if (this._respawnSource)
            return; // one pending respawn at a time
        if (this._respawnCount >= MAX_RESPAWNS) {
            this._spawned = false;
            this._setStatus(_('VR Bridge'), 'gvrb-error');
            this._icon.opacity = 120;
            this._hintItem.visible = true;
            this._hintItem.label.set_text(
                _('Daemon keeps crashing — re-enable the extension to retry'));
            return;
        }
        this._respawnCount += 1;
        this._respawnSource = GLib.timeout_add(GLib.PRIORITY_DEFAULT, RESPAWN_DELAY_MS,
            () => {
                this._respawnSource = 0;
                if (this._alive && !this._shuttingDown)
                    this._trySpawnDaemon();
                return GLib.SOURCE_REMOVE;
            });
    }

    // ---- actions ----

    async _refreshDebugState() {
        if (!this._alive || !this._props)
            return;
        try {
            const [v] = await this._props.GetAsync(IFACE, 'DebugLogging');
            if (!this._alive)
                return;
            this._debugOn = Boolean(v.recursiveUnpack());
        } catch (e) {
            // daemon not running — keep the last known value
        }
        this._updateDebugLabel();
    }

    async _toggleDebug() {
        if (!this._alive || !this._props)
            return;
        const next = !this._debugOn;
        try {
            await this._props.SetAsync(IFACE, 'DebugLogging',
                new GLib.Variant('b', next));
            if (!this._alive)
                return;
            this._debugOn = next;
        } catch (e) {
            // not running / failed — leave state untouched
        }
        this._updateDebugLabel();
    }

    async _reconnect() {
        if (!this._alive || !this._service)
            return;
        this._setStatus(_('Reconnecting…'), 'gvrb-waiting');
        try {
            await this._service.ReconnectAsync();
        } catch (e) {
            if (this._alive)
                this._showNotRunning();
        }
        // the next poll (~2 s) will refresh the real state
    }

    // ---- laser dial-in controls (offset + hide) ----
    //
    // Persisted to $XDG_RUNTIME_DIR/gnome-vr-bridge/laser-control.json and
    // re-read live by the forwarder. A side channel on purpose: the daemon
    // stays untouched and the values survive reboots. (File APIs verified
    // against this shell's gjs: replace_contents / load_contents.)

    // Live channel: $XDG_RUNTIME_DIR/gnome-vr-bridge/ (tmpfs — the forwarder
    // reads this). Durable copy: ~/.config/gnome-vr-bridge/ (survives reboot);
    // seeded back into the runtime dir on enable so settings + calibration
    // persist across reboots. (File APIs verified against this shell's gjs:
    // replace_contents / load_contents.)
    _ctlPath() {
        const dir = GLib.get_user_runtime_dir();
        if (!dir)
            return null;
        return GLib.build_filenamev(
            [dir, 'gnome-vr-bridge', 'laser-control.json']);
    }

    _configDir() {
        const cfg = GLib.get_user_config_dir();
        if (!cfg)
            return null;
        return GLib.build_filenamev([cfg, 'gnome-vr-bridge']);
    }

    _configPath(name) {
        const dir = this._configDir();
        return dir ? GLib.build_filenamev([dir, name]) : null;
    }

    _writeJson(path, data) {
        try {
            const file = Gio.File.new_for_path(path);
            const parent = file.get_parent();
            if (parent && !parent.query_exists(null))
                parent.make_directory_with_parents(null);
            // ASCII-safe string → bytes (the JSON payload is pure ASCII)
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

    _readJson(path) {
        try {
            const [ok, contents] =
                Gio.File.new_for_path(path).load_contents(null);
            if (!ok || !contents)
                return null;
            let text = '';
            for (let i = 0; i < contents.length; i++)
                text += String.fromCharCode(contents[i]);
            return JSON.parse(text);
        } catch (e) {
            return null;
        }
    }

    // Copy the durable config into the runtime dir if the runtime copy is
    // missing (first boot after a reboot / fresh runtime dir).
    _seedFromConfig() {
        const cfg = this._configDir();
        if (!cfg)
            return;
        for (const name of ['laser-control.json', 'laser-calibration.json']) {
            const src = GLib.build_filenamev([cfg, name]);
            const dstPath = this._ctlPath();
            if (!dstPath)
                continue;
            const dst = GLib.build_filenamev(
                [GLib.get_user_runtime_dir(), 'gnome-vr-bridge', name]);
            if (!Gio.File.new_for_path(dst).query_exists(null) &&
                Gio.File.new_for_path(src).query_exists(null)) {
                try {
                    Gio.File.new_for_path(src).copy_destination(
                        Gio.File.new_for_path(dst),
                        Gio.FileCopyFlags.OVERWRITE, null, null, null);
                } catch (e) {
                    // non-fatal
                }
            }
        }
    }

    _loadLaserControl() {
        this._seedFromConfig();
        const path = this._ctlPath();
        if (!path)
            return;
        const obj = this._readJson(path);
        if (obj) {
            this._laserOffsetX = Number(obj.offset_x) || 0;
            this._laserOffsetY = Number(obj.offset_y) || 0;
            this._hideVrCursor = Boolean(obj.hide_vr_cursor);
        }
        this._updateLaserControlLabel();
    }

    _writeLaserControl() {
        const data = JSON.stringify({
            offset_x: this._laserOffsetX,
            offset_y: this._laserOffsetY,
            hide_vr_cursor: this._hideVrCursor,
            calibrate: this._calibrate,
        });
        const path = this._ctlPath();
        if (path)
            this._writeJson(path, data);
        // mirror to the durable config (survives reboot)
        const cfgPath = this._configPath('laser-control.json');
        if (cfgPath)
            this._writeJson(cfgPath, data);
    }

    _updateLaserControlLabel() {
        if (this._offsetLabelItem) {
            const fx = this._laserOffsetX >= 0 ? '+' : '';
            const fy = this._laserOffsetY >= 0 ? '+' : '';
            this._offsetLabelItem.label.set_text(
                `Offset  X: ${fx}${this._laserOffsetX.toFixed(1)}  ` +
                `Y: ${fy}${this._laserOffsetY.toFixed(1)}`);
        }
        if (this._hideCursorItem)
            this._hideCursorItem.label.set_text(this._hideVrCursor ?
                _('Hide VR cursor: on') : _('Hide VR cursor: off'));
    }

    _adjustOffset(axis, delta) {
        if (axis === 'x')
            this._laserOffsetX += delta;
        else
            this._laserOffsetY += delta;
        this._updateLaserControlLabel();
        this._writeLaserControl();
    }

    _resetOffset() {
        this._laserOffsetX = 0;
        this._laserOffsetY = 0;
        this._updateLaserControlLabel();
        this._writeLaserControl();
    }

    _toggleHideCursor() {
        this._hideVrCursor = !this._hideVrCursor;
        this._updateLaserControlLabel();
        this._writeLaserControl();
    }

    // ---- probe-driven laser↔cursor calibration ----
    //
    // Request flow: write calibrate:true into laser-control.json → the
    // forwarder (acting on the false→true edge) parks the GNOME arrow, the
    // user lands the VR laser on it twice, and the forwarder fits the
    // UV→screen affine and saves laser-calibration.json. Progress comes back
    // via calibration-status.json, polled here. On completion we reset
    // calibrate:false so the next calibration re-triggers the edge.

    _calibStatusPath() {
        const dir = GLib.get_user_runtime_dir();
        if (!dir)
            return null;
        return GLib.build_filenamev(
            [dir, 'gnome-vr-bridge', 'calibration-status.json']);
    }

    _startCalibration() {
        if (this._calibPollSource)
            return; // already running
        this._calibrate = true;
        this._calibState = '';
        this._writeLaserControl();
        this._updateCalibLabel();
        this._calibPollSource = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 500,
            () => {
                this._pollCalibStatus();
                return GLib.SOURCE_CONTINUE;
            });
    }

    _pollCalibStatus() {
        if (!this._alive) {
            this._stopCalibrationPoll();
            return;
        }
        const path = this._calibStatusPath();
        const st = path ? this._readJson(path) : null;
        const state = st ? st.state : '';
        const detail = st ? (st.detail || '') : '';
        if (state !== this._calibState) {
            this._calibState = state;
            this._updateCalibLabel();
        }
        if (state === 'done' || state === 'failed') {
            // reset the request so the next calibration re-triggers the edge
            this._calibrate = false;
            this._writeLaserControl();
            this._stopCalibrationPoll();
            // mirror the finished calibration into the durable config
            this._mirrorCalibrationToConfig();
            this._updateCalibLabel();
        }
    }

    _stopCalibrationPoll() {
        if (this._calibPollSource) {
            GLib.source_remove(this._calibPollSource);
            this._calibPollSource = 0;
        }
    }

    // The forwarder writes laser-calibration.json into the runtime dir; copy
    // it to ~/.config so it survives a reboot (seeded back on enable).
    _mirrorCalibrationToConfig() {
        const dir = GLib.get_user_runtime_dir();
        const cfgPath = this._configPath('laser-calibration.json');
        if (!dir || !cfgPath)
            return;
        const src = GLib.build_filenamev([dir, 'gnome-vr-bridge', 'laser-calibration.json']);
        const obj = this._readJson(src);
        if (obj)
            this._writeJson(cfgPath, JSON.stringify(obj));
    }

    _updateCalibLabel() {
        if (!this._calibItem)
            return;
        const running = this._calibPollSource !== 0;
        this._calibItem.label.set_text(running ?
            _('Calibrating…') : _('Calibrate laser ↔ cursor…'));
        this._calibDetailItem.visible = running || this._calibState === 'done' ||
            this._calibState === 'failed';
        let txt = '';
        switch (this._calibState) {
        case 'phase1':
            txt = _('Anchor 1: land the VR laser on the GNOME arrow, hold still');
            break;
        case 'phase2':
            txt = _('Anchor 2: land the laser on the (moved) arrow, hold still');
            break;
        case 'done':
            txt = _('Done — the GNOME arrow now sits on the VR laser');
            break;
        case 'failed':
            txt = _('Failed — hold steadier on the arrow and retry');
            break;
        default:
            txt = running ? _('Starting… (is VR running?)') : '';
        }
        this._calibDetailItem.label.set_text(txt);
    }

    // ---- UI updates ----

    _onStatus(d) {
        this._running = true;
        // a daemon that has been up for a while proves the respawn streak
        // over — let future crashes be respawned again
        if ((d.uptime_s ?? 0) > 60)
            this._respawnCount = 0;
        const stats = d.stats ?? {};
        const devices = d.devices ?? {};

        let label;
        let cls;
        let opacity;
        switch (d.state) {
        case 'ready':
            label = _('Connected');
            cls = 'gvrb-ready';
            opacity = 255;
            break;
        case 'connecting':
            label = d.awaiting_approval
                ? _('Waiting for consent dialog…')
                : _('Connecting…');
            cls = 'gvrb-waiting';
            opacity = 180;
            break;
        case 'eis-connecting':
            label = _('Starting virtual devices…');
            cls = 'gvrb-waiting';
            opacity = 180;
            break;
        case 'failed':
            label = _('Failed');
            cls = 'gvrb-error';
            opacity = 180;
            break;
        default: // disconnected
            label = _('Disconnected');
            cls = 'gvrb-off';
            opacity = 120;
        }

        this._setStatus(`${_('VR Bridge')}: ${label}`, cls);
        this._icon.opacity = opacity;

        const seat = d.seat ? ` · ${d.seat}` : '';
        this._detailItem.label.set_text(`${_('Uptime')}: ${d.uptime_s ?? 0}s${seat}`);

        const ready = [];
        if (devices.pointer?.ready)
            ready.push('pointer');
        if (devices.pointer_abs?.ready)
            ready.push('abs-pointer');
        if (devices.keyboard?.ready)
            ready.push('keyboard');
        this._devicesItem.label.set_text(
            `${_('Devices')}: ${ready.length > 0 ? ready.join(', ') : '—'}`);

        // VR input forwarder state (daemon auto-runs it while SteamVR lives)
        const vr = d.vr_forward ?? {};
        const vrStates = {
            running: _('running'),
            waiting: _('waiting for bridge session'),
            stopped: _('idle — starts with SteamVR'),
            gave_up: _('failing — check journal'),
            exited: _('exited — retrying'),
        };
        const pid = (vr.state === 'running' && vr.pid) ? ` (pid ${vr.pid})` : '';
        this._vrInputItem.label.set_text(`VR input: ${vrStates[vr.state] ?? '—'}${pid}`);

        this._statsItem.label.set_text(
            `${stats.commands_total ?? 0} cmds · ${stats.errors ?? 0} err · ${stats.reconnects ?? 0} recon`);

        this._detailItem.visible = true;
        this._vrInputItem.visible = true;
        this._devicesItem.visible = true;
        this._statsItem.visible = true;
        this._hintItem.visible = false;

        if (d.state === 'failed' && d.last_error)
            this._detailItem.label.set_text(`${_('Uptime')}: ${d.uptime_s ?? 0}s — ${d.last_error}`);
    }

    _showNotRunning() {
        if (!this._alive)
            return;
        this._running = false;
        this._setStatus(`${_('VR Bridge')}: ${_('daemon not running')}`, 'gvrb-off');
        this._icon.opacity = 90;
        this._detailItem.visible = false;
        this._vrInputItem.visible = false;
        this._devicesItem.visible = false;
        this._statsItem.visible = false;
        this._hintItem.visible = true;
        if (!this._spawnGaveUp && this._respawnCount < MAX_RESPAWNS)
            this._hintItem.label.set_text(_('Starting daemon…'));
        this._updateDebugLabel();
    }

    _setStatus(text, cls) {
        this._statusItem.label.set_text(text);
        const label = this._statusItem.label;
        for (const c of STATE_CLASSES)
            label.remove_style_class_name(c);
        if (cls)
            label.add_style_class_name(cls);
    }

    _updateDebugLabel() {
        const state = this._running
            ? (this._debugOn ? _('on') : _('off'))
            : _('unknown');
        this._debugItem.label.set_text(`${_('Debug logging')}: ${state}`);
    }

    // ---- lifecycle ----

    // ---- shell diagnostics D-Bus service ----

    _startDiagnostics() {
        this._diagNameId = 0;
        this._diagConn = null;
        this._diagRegId = 0;
        try {
            this._diagNameId = Gio.bus_own_name(Gio.BusType.SESSION, DIAG_BUS_NAME,
                Gio.BusNameOwnerFlags.ALLOW_REPLACEMENT | Gio.BusNameOwnerFlags.REPLACE,
                (connection, name) => {
                    if (!this._alive)
                        return;
                    this._diagConn = connection;
                    try {
                        this._diagRegId = connection.register_object_with_closures2(
                            DIAG_OBJ_PATH, DIAG_IFACE_INFO, diagMethod, null, null);
                    } catch (e) {
                        global.logError(`gnome-vr-bridge: diagnostics register failed: ${e.message}`);
                    }
                },
                null, null);
        } catch (e) {
            global.logError(`gnome-vr-bridge: diagnostics own_name failed: ${e.message}`);
        }
    }

    _stopDiagnostics() {
        if (this._diagConn && this._diagRegId) {
            try {
                this._diagConn.unregister_object(this._diagRegId);
            } catch (e) {
                // already gone — fine
            }
            this._diagRegId = 0;
        }
        if (this._diagNameId) {
            Gio.bus_unown_name(this._diagNameId);
            this._diagNameId = 0;
        }
        this._diagConn = null;
    }

    shutdown() {
        this._shuttingDown = true;
        this._alive = false;
        this._stopDiagnostics();
        this._stopCalibrationPoll();
        if (this._pollSource) {
            GLib.source_remove(this._pollSource);
            this._pollSource = 0;
        }
        if (this._respawnSource) {
            GLib.source_remove(this._respawnSource);
            this._respawnSource = 0;
        }

        // Only a daemon WE spawned is stopped here. An adopted (external)
        // daemon is left running — it is not ours to kill.
        if (this._spawned && this._daemonProc && !this._procExited) {
            const proc = this._daemonProc;
            // graceful: ask the daemon to quit (clean EIS/session teardown)
            if (this._service) {
                try {
                    this._service.QuitAsync().catch(() => {});
                } catch (e) {
                    // ignore — force_exit fallback below
                }
            }
            // fallback: SIGKILL after the grace period if it ignored Quit
            // (_procExited is marked by the wait_async callback even when
            // the indicator is already shut down)
            GLib.timeout_add(GLib.PRIORITY_DEFAULT, QUIT_GRACE_MS, () => {
                if (!this._procExited) {
                    try {
                        proc.force_exit();
                    } catch (e) {
                        // already gone — fine
                    }
                }
                return GLib.SOURCE_REMOVE;
            });
        }

        this._daemonProc = null;
        this._service = null;
        this._props = null;
    }
});

export default class GnomeVrBridgeExtension extends Extension {
    enable() {
        this._indicator = new BridgeIndicator(this);
        Main.panel.addToStatusArea(this.uuid, this._indicator);
    }

    disable() {
        this._indicator?.shutdown();
        this._indicator?.destroy();
        this._indicator = null;
    }
}
