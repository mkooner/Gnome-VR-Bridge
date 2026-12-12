// SPDX-License-Identifier: GPL-3.0-only
// GNOME VR Bridge — extension preferences.
//
// Opened from the settings (gear) button of ANY extensions app: Extension
// Manager calls org.gnome.Shell.Extensions.LaunchExtensionPrefs(uuid) and
// gnome-shell hosts the window; the old Extensions app imports this module
// in-process (its dialog code and the shell's are byte-identical). The
// contract (verified on GNOME 51.2, gnome-shell js/dbusServices/extensions/):
//   * the DEFAULT export must be an ExtensionPreferences subclass;
//   * the host constructs it with {...metadata, dir, path} and calls
//     fillPreferencesWindow(Adw.PreferencesWindow) — the base implementation
//     wraps the widget from getPreferencesWidget() into a page;
//   * an extension "has prefs" (gear visible) iff prefs.js exists in the
//     extension dir (shell js/ui/extensionSystem.js: hasPrefs =
//     dir.get_child('prefs.js').query_exists());
//   * errors surface as the host's error page with a copyable report.
//
// NOTE: this code runs INSIDE the gnome-shell process — keep it light:
// no blocking I/O, subprocess launches only.

import Adw from 'gi://Adw';
import Gio from 'gi://Gio';
import Gtk from 'gi://Gtk';

import {ExtensionPreferences, gettext as _}
    from 'resource:///org/gnome/Shell/Extensions/js/extensions/prefs.js';

export default class GnomeVrBridgePrefs extends ExtensionPreferences {
    getPreferencesWidget() {
        const page = new Adw.PreferencesPage();
        const group = new Adw.PreferencesGroup({
            title: _('Calibration'),
            description: _('Align the VR laser with the GNOME cursor.'),
        });

        const row = new Adw.ActionRow({
            title: _('Calibration app'),
            subtitle: _('Offset dials, hide-VR-cursor and the two-anchor ' +
                        'calibration flow'),
        });
        const button = new Gtk.Button({
            label: _('Launch'),
            valign: Gtk.Align.CENTER,
        });
        button.connect('clicked', () => this._launchCalibrationApp());
        row.add_suffix(button);
        row.activatable_widget = button;
        group.add(row);

        page.add(group);
        return page;
    }

    // Same launch as the top-bar panel menu: the app is single-instance,
    // so a second launch just focuses the existing window.
    _launchCalibrationApp() {
        const appPath = `${this.path}/calibration-app.js`;
        try {
            Gio.Subprocess.new(['gjs', appPath], Gio.SubprocessFlags.NONE);
        } catch (e) {
            logError(e, `Cannot launch calibration app at ${appPath}`);
        }
    }
}
