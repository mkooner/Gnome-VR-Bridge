// GNOME VR Bridge — GNOME Shell extension (status & control UI).
//
// Talks to the gnome-vr-bridge daemon over the session bus:
//   bus name  io.github.gnomevrbridge
//   path      /io/github/gnomevrbridge
//   interface io.github.gnomevrbridge.Service1
//
// The daemon owns the EIS portal session and the VR input socket; this
// extension is UI only (status indicator + reconnect + debug toggle). It
// never touches input devices itself.
//
// Robustness rules (the shell must never crash because of this extension):
//   - every async D-Bus callback checks `_alive` first (calls can resolve
//     after disable())
//   - every D-Bus interaction is wrapped; a dead daemon degrades to a
//     "not running" state and self-heals on the next poll
//   - proxy construction is lazy: it succeeds even when the daemon is not
//     running, so no proxy re-creation logic is needed

import Clutter from 'gi://Clutter';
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

const BridgeIndicator = GObject.registerClass({
    GTypeName: 'GnomeVrBridgeIndicator',
}, class BridgeIndicator extends PanelMenu.Button {
    _init(extension) {
        super._init(0.0, _('GNOME VR Bridge'));

        this._extension = extension;
        this._alive = true;        // false once disabled
        this._running = false;     // daemon reachable & answered
        this._pollInFlight = false;
        this._pollSource = 0;
        this._service = null;
        this._props = null;
        this._debugOn = false;

        const iconPath = `${extension.path}/icons/bridge-symbolic.svg`;
        this._icon = new St.Icon({
            gicon: Gio.icon_new_for_string(iconPath),
            icon_size: 16,
            style_class: 'system-status-icon',
        });
        this.add_child(this._icon);
        this._icon.opacity = 90; // dimmed until the first successful poll

        this._buildMenu();
        this._connectProxies();
    }

    // ---- menu ----

    _buildMenu() {
        this._statusItem = new PopupMenu.PopupMenuItem(_('VR Bridge: …'));
        this._detailItem = new PopupMenu.PopupMenuItem('');
        this._detailItem.label.add_style_class_name('gvrb-dim');
        this._devicesItem = new PopupMenu.PopupMenuItem('');
        this._devicesItem.label.add_style_class_name('gvrb-dim');
        this._statsItem = new PopupMenu.PopupMenuItem('');
        this._statsItem.label.add_style_class_name('gvrb-dim');
        this._hintItem = new PopupMenu.PopupMenuItem('');
        this._hintItem.label.add_style_class_name('gvrb-dim');

        this.menu.addMenuItem(this._statusItem);
        this.menu.addMenuItem(this._detailItem);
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
                    // construction failures are rare (lazy binding); polling
                    // will surface the real state anyway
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
            if (this._alive)
                this._showNotRunning();
        } finally {
            this._pollInFlight = false;
        }
    }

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

    // ---- UI updates ----

    _onStatus(d) {
        this._running = true;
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

        this._statsItem.label.set_text(
            `${stats.commands_total ?? 0} cmds · ${stats.errors ?? 0} err · ${stats.reconnects ?? 0} recon`);

        this._detailItem.visible = true;
        this._devicesItem.visible = true;
        this._statsItem.visible = true;
        this._hintItem.visible = false;

        if (d.state === 'failed' && d.last_error)
            this._detailItem.label.set_text(`${_('Uptime')}: ${d.uptime_s ?? 0}s — ${d.last_error}`);
    }

    _showNotRunning() {
        this._running = false;
        this._setStatus(`${_('VR Bridge')}: ${_('daemon not running')}`, 'gvrb-off');
        this._icon.opacity = 90;
        this._detailItem.visible = false;
        this._devicesItem.visible = false;
        this._statsItem.visible = false;
        this._hintItem.visible = true;
        this._hintItem.label.set_text(
            _('Start the daemon: gnome-vr-bridge'));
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

    shutdown() {
        this._alive = false;
        if (this._pollSource) {
            GLib.source_remove(this._pollSource);
            this._pollSource = 0;
        }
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