// btsync — tuile des Paramètres rapides (GNOME Shell 50).
//
// L'extension ne fait aucun traitement audio : elle lit l'état publié par le démon
// ($XDG_RUNTIME_DIR/btsync/status.json) et passe par la commande `btsync` pour agir
// (enable/disable, keepalive, calibrate). Le choix de la sortie par défaut passe par le
// mixeur de GNOME, comme le menu son.

import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Gio from 'gi://Gio';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import * as ModalDialog from 'resource:///org/gnome/shell/ui/modalDialog.js';
import * as Dialog from 'resource:///org/gnome/shell/ui/dialog.js';
import * as Volume from 'resource:///org/gnome/shell/ui/status/volume.js';
import {Slider} from 'resource:///org/gnome/shell/ui/slider.js';
import St from 'gi://St';
import {QuickMenuToggle, SystemIndicator} from 'resource:///org/gnome/shell/ui/quickSettings.js';

const SINK_NAME = 'btsync';
const ICON = 'audio-speakers-symbolic';
const POLL_S = 2;
const STALE_S = 6;
const PENDING_MS = 5000;
const UI_PREFS = GLib.build_filenamev([GLib.get_user_config_dir(), 'btsync', 'extension.json']);

function loadUiPrefs() {
    try {
        const [, bytes] = GLib.file_get_contents(UI_PREFS);
        return JSON.parse(new TextDecoder().decode(bytes));
    } catch {
        return {};
    }
}

function saveUiPrefs(prefs) {
    try {
        GLib.mkdir_with_parents(GLib.path_get_dirname(UI_PREFS), 0o755);
        GLib.file_set_contents(UI_PREFS, JSON.stringify(prefs));
    } catch (e) {
        console.error(`btsync: ${e}`);
    }
} // le démon réécrit status.json chaque seconde

function btsyncBinary() {
    const local = GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', 'btsync']);
    return GLib.file_test(local, GLib.FileTest.IS_EXECUTABLE) ? local : GLib.find_program_in_path('btsync');
}

function readStatus() {
    const path = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'btsync', 'status.json']);
    try {
        const [ok, bytes] = GLib.file_get_contents(path);
        if (!ok)
            return null;
        const s = JSON.parse(new TextDecoder().decode(bytes));
        const age = Date.now() / 1000 - (s.updated_unix ?? 0);
        return age <= STALE_S ? s : null;
    } catch {
        return null;
    }
}

/** Lance `btsync args…` ; rappelle `done(ok, sortie)` à la fin. */
function runBtsync(args, done = () => {}) {
    const bin = btsyncBinary();
    if (!bin) {
        done(false, 'commande btsync introuvable (~/.local/bin/btsync)');
        return null;
    }
    try {
        const proc = Gio.Subprocess.new([bin, ...args],
            Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_MERGE);
        proc.communicate_utf8_async(null, null, (p, res) => {
            let out = '';
            try {
                [, out] = p.communicate_utf8_finish(res);
            } catch (e) {
                out = String(e);
            }
            done(p.get_successful(), out ?? '');
        });
        return proc;
    } catch (e) {
        done(false, String(e));
        return null;
    }
}

/**
 * Interrupteur qui bascule sans fermer le menu : par défaut GNOME ferme les Paramètres
 * rapides à chaque clic sur un élément, ce qui oblige à rouvrir pour régler la suite.
 */
function stayOpen(item) {
    item.activate = function () {
        if (this._switch?.mapped)
            this.toggle();
    };
    return item;
}

/** Élément cliquable qui exécute `fn` sans fermer le menu. */
function clickStayOpen(item, fn) {
    item.activate = () => fn();
    return item;
}

function fmtMs(v) {
    return v === null || v === undefined ? '–' : `${Math.round(v)} ms`;
}

/** Résumé lisible de la sortie de `btsync calibrate --apply`. */
function summarizeCalibration(ok, out) {
    const lines = out.split('\n');
    const gap = lines.find(l => l.startsWith('Écart entre sorties'));
    const bad = lines.filter(l => l.includes('❌')).map(l => l.trim().replace(/\s{2,}/g, ' '));
    if (out.includes('Offsets enregistrés'))
        return ['Calibration réussie', `${gap ?? ''}\nNouveaux réglages appliqués.`.trim()];
    if (out.includes('mesure rejetée'))
        return ['Calibration rejetée, rien n’a changé', [...bad, 'Rapprochez les sorties du micro (écouteurs hors des oreilles) et réessayez.'].join('\n')];
    const last = lines.filter(l => l.trim()).slice(-2).join('\n');
    return [ok ? 'Calibration terminée' : 'Calibration impossible', last];
}

const BtsyncToggle = GObject.registerClass(
class BtsyncToggle extends QuickMenuToggle {
    _init() {
        super._init({
            title: 'btsync',
            subtitle: '…',
            iconName: ICON,
            toggleMode: false,
        });
        this.menu.setHeader(ICON, 'btsync', 'Toutes les sorties en même temps');

        this._mixer = Volume.getMixerControl();
        this._mixerIds = [
            this._mixer.connect('default-sink-changed', () => this._sync()),
            this._mixer.connect('stream-added', () => this._sync()),
            this._mixer.connect('stream-removed', () => this._sync()),
        ];
        this._previousSink = null;
        this._status = null;
        this._calibrating = null;
        // Choix faits dans le menu, gardés quelques secondes : le temps que le service les
        // applique et les publie dans status.json (sinon l'interrupteur revient en arrière).
        this._pending = new Map();
        this._offsetTimers = new Map();
        this._prefs = loadUiPrefs();

        this.connect('clicked', () => this._toggleDefault());

        this._outputs = new PopupMenu.PopupMenuSection();
        this.menu.addMenuItem(this._outputs);

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._keepAlive = stayOpen(new PopupMenu.PopupSwitchMenuItem('Liaisons toujours actives', false));
        this._keepAlive.connect('toggled', (_i, on) => {
            this._hold('keepalive', on);
            this._command(['keepalive', on ? 'on' : 'off']);
        });
        this.menu.addMenuItem(this._keepAlive);

        // LE Audio : auto / forcé / désactivé. « Forcé » n'est proposé que si le PC le permet.
        this._le = new PopupMenu.PopupSubMenuMenuItem('LE Audio : auto');
        this._leItems = {};
        for (const [mode, text] of [['auto', 'Automatique (si PC et écouteurs le gèrent)'],
            ['force', 'Forcé (LE Audio uniquement)'], ['off', 'Désactivé (Bluetooth classique)']]) {
            const it = clickStayOpen(new PopupMenu.PopupMenuItem(text), () => {
                this._hold('le', mode);
                this._command(['le', mode]);
                this._sync();
            });
            this._le.menu.addMenuItem(it);
            this._leItems[mode] = it;
        }
        this.menu.addMenuItem(this._le);

        this._manual = stayOpen(new PopupMenu.PopupSwitchMenuItem('Réglage manuel du décalage', !!this._prefs.manual_offset));
        this._manual.connect('toggled', (_i, on) => {
            this._prefs.manual_offset = on;
            saveUiPrefs(this._prefs);
            this._outputsSig = null;
            this._sync();
        });
        this.menu.addMenuItem(this._manual);

        this._calibrate = new PopupMenu.PopupImageMenuItem('Recalibrer…', 'audio-input-microphone-symbolic');
        this._calibrate.connect('activate', () => this._askCalibration());
        this.menu.addMenuItem(this._calibrate);

        this._start = new PopupMenu.PopupImageMenuItem('Démarrer le service btsync', 'media-playback-start-symbolic');
        this._start.connect('activate', () => this._startDaemon());
        this.menu.addMenuItem(this._start);

        this._info = new PopupMenu.PopupMenuItem('', {reactive: false, can_focus: false});
        this._info.label.add_style_class_name('btsync-info');
        this.menu.addMenuItem(this._info);

        this._refresh();
        this._timer = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, POLL_S, () => {
            this._refresh();
            return GLib.SOURCE_CONTINUE;
        });
    }

    _btsyncSink() {
        return this._mixer.get_sinks().find(s => s.get_name() === SINK_NAME) ?? null;
    }

    _isDefault() {
        const d = this._mixer.get_default_sink();
        return d !== null && d.get_name() === SINK_NAME;
    }

    _toggleDefault() {
        const sink = this._btsyncSink();
        if (this._isDefault()) {
            // Retour à la sortie d'avant, sinon à la première sortie réelle disponible.
            const back = this._mixer.get_sinks().find(s => s.get_name() === this._previousSink) ??
                this._mixer.get_sinks().find(s => s.get_name() !== SINK_NAME);
            if (back)
                this._mixer.set_default_sink(back);
        } else if (sink) {
            this._previousSink = this._mixer.get_default_sink()?.get_name() ?? null;
            this._mixer.set_default_sink(sink);
        } else {
            Main.notify('btsync', this._status
                ? 'Aucune sortie dans le groupe : activez-en au moins une dans le menu.'
                : 'Le service btsync ne tourne pas.');
        }
        this._sync();
    }

    _hold(key, value) {
        this._pending.set(key, {value, until: Date.now() + PENDING_MS});
    }

    /** Valeur choisie dans le menu si elle est encore récente, sinon celle du service. */
    _held(key, fromStatus) {
        const p = this._pending.get(key);
        if (p && Date.now() < p.until) {
            if (p.value === fromStatus)
                this._pending.delete(key); // le service l'a appliquée
            return p.value;
        }
        this._pending.delete(key);
        return fromStatus;
    }

    _command(args) {
        runBtsync(args, (ok, out) => {
            if (!ok) {
                this._pending.clear();
                Main.notify('btsync', out.trim() || `échec : btsync ${args.join(' ')}`);
            }
            this._refresh();
        });
    }

    _startDaemon() {
        const bin = btsyncBinary();
        if (!bin) {
            Main.notify('btsync', 'Commande btsync introuvable (~/.local/bin/btsync).');
            return;
        }
        // Service installé (btsyncd.service) si possible ; sinon unité transitoire. Dans les deux
        // cas le démon ne dépend pas de gnome-shell et se relance s'il plante.
        const run = (argv, next) => {
            try {
                const p = Gio.Subprocess.new(argv, Gio.SubprocessFlags.STDERR_SILENCE);
                p.wait_async(null, (_p, res) => {
                    try {
                        p.wait_finish(res);
                    } catch {}
                    next(p.get_successful());
                });
            } catch (e) {
                next(false);
            }
        };
        run(['systemctl', '--user', 'start', 'btsyncd.service'], ok => {
            if (ok)
                return;
            run(['systemd-run', '--user', '--unit=btsyncd-transient', '--collect',
                '-p', 'Restart=on-failure', bin, 'daemon'], ok2 => {
                if (!ok2)
                    Main.notify('btsync', 'Démarrage du service impossible (voir journalctl --user).');
            });
        });
    }

    _askCalibration() {
        const enabled = (this._status?.outputs ?? []).filter(o => o.enabled && o.node_state);
        if (enabled.length < 2) {
            Main.notify('btsync', 'Il faut au moins deux sorties actives dans le groupe pour calibrer.');
            return;
        }
        const dialog = new ModalDialog.ModalDialog({styleClass: 'btsync-dialog'});
        dialog.contentLayout.add_child(new Dialog.MessageDialogContent({
            title: 'Recalibrer la synchro',
            description:
                `Sorties mesurées : ${enabled.map(o => o.name).join(', ')}.\n\n` +
                '• Sortez les écouteurs de vos oreilles et posez-les près du PC, comme les enceintes.\n' +
                '• Des « tchirps » vont jouer environ 20 secondes, à votre volume actuel.\n' +
                '• Le micro interne du PC écoute ; restez silencieux.\n\n' +
                'Si la mesure n’est pas fiable, rien n’est modifié.',
        }));
        dialog.addButton({label: 'Annuler', action: () => dialog.close(), key: Clutter.KEY_Escape});
        dialog.addButton({
            label: 'Lancer la mesure',
            default: true,
            action: () => {
                dialog.close();
                this._runCalibration();
            },
        });
        dialog.open();
    }

    _runCalibration() {
        if (this._calibrating)
            return;
        this._calibrating = runBtsync(['calibrate', '--apply', '--warmup', '8', '--reps', '8'], (ok, out) => {
            this._calibrating = null;
            const [title, body] = summarizeCalibration(ok, out);
            Main.notify(title, body);
            this._refresh();
        });
        this._refresh();
    }

    _refresh() {
        this._status = readStatus();
        this._sync();
    }

    _sync() {
        const s = this._status;
        const outs = (s?.outputs ?? []).map(o => ({
            ...o,
            enabled: this._held(`out:${o.label}`, o.enabled),
            offset_ms: this._held(`off:${o.label}`, o.offset_ms ?? 0),
        }));
        const grouped = outs.filter(o => o.enabled && o.node_state);

        this.checked = this._isDefault();
        if (this._calibrating)
            this.subtitle = 'Calibration en cours…';
        else if (!s)
            this.subtitle = 'Service arrêté';
        else if (grouped.length === 0)
            this.subtitle = 'Aucune sortie';
        else
            this.subtitle = `${grouped.length} sortie${grouped.length > 1 ? 's' : ''} · ${fmtMs(s.announced_latency_ms)}`;

        this._start.visible = !s;
        this._keepAlive.visible = !!s;
        this._manual.visible = !!s;
        this._le.visible = !!s;
        if (s) {
            const mode = this._held('le', s.le_mode || 'auto');
            const names = {auto: 'auto', force: 'forcé', off: 'désactivé'};
            this._le.label.text = `LE Audio : ${names[mode] ?? mode}` +
                (s.pc_le_audio ? '' : ' (PC non compatible)');
            for (const [m, it] of Object.entries(this._leItems))
                it.setOrnament(m === mode ? PopupMenu.Ornament.CHECK : PopupMenu.Ornament.NONE);
            this._leItems.force.setSensitive(!!s.pc_le_audio);
            this._leItems.force.label.text = s.pc_le_audio ? 'Forcé (LE Audio uniquement)'
                : 'Forcé : impossible, Bluetooth du PC < 5.2';
        }
        this._calibrate.visible = !!s;
        this._calibrate.setSensitive(!this._calibrating);
        this._keepAlive.setToggleState(this._held('keepalive', !!s?.keep_alive));
        this._info.label.text = s
            ? (this.checked ? 'Sortie son actuelle : toutes les sorties ci-dessus'
                : 'Cliquez sur la tuile pour jouer sur toutes les sorties')
            : 'Le service se lance aussi automatiquement à la connexion s’il est installé.';

        // Reconstruire la liste seulement si elle a changé (sinon le menu ouvert clignote).
        const sig = JSON.stringify([!!this._prefs.manual_offset, outs.map(o => [o.label, o.name, o.enabled, o.codec,
            Math.round(o.total_latency_ms ?? -1), Math.round(o.offset_ms ?? 0), o.latency_source])]);
        if (sig === this._outputsSig)
            return;
        this._outputs.removeAll();
        for (const o of outs) {
          try {
            const item = stayOpen(new PopupMenu.PopupSwitchMenuItem(o.name, o.enabled));
            const source = {
                'filaire': 'filaire', 'le-audio': 'LE Audio', 'delay-report': 'annoncée',
                'calibrée': 'calibrée', 'estimée': 'estimée',
            }[o.latency_source] ?? '';
            const detail = !o.enabled ? 'hors du groupe'
                : `${(o.codec ?? '').toUpperCase() || '…'} · ${fmtMs(o.total_latency_ms)}` +
                  (source ? ` · ${source}` : '');
            item.label.text = `${o.name}\n${detail}`;
            item.label.add_style_class_name('btsync-output');
            item.connect('toggled', (_i, on) => {
                this._hold(`out:${o.label}`, on);
                this._command([on ? 'enable' : 'disable', o.label]);
            });
            this._outputs.addMenuItem(item);
            if (o.enabled && o.sink)
                this._outputs.addMenuItem(this._volumeItem(o.sink));
            if (o.enabled && this._prefs.manual_offset)
                this._outputs.addMenuItem(this._offsetItem(o));
          } catch (e) {
            // Une sortie mal décrite ne doit pas vider toute la liste.
            console.error(`btsync: sortie ${o?.label} : ${e}`);
          }
        }
        this._outputsSig = sig; // seulement une fois la liste construite
        if (s && outs.length === 0)
            this._outputs.addMenuItem(new PopupMenu.PopupMenuItem('Aucune sortie détectée', {reactive: false}));
    }

    /** Réglage manuel du décalage : « + » = l'appareil joue plus tôt (les autres attendent). */
    _offsetItem(o) {
        const item = new PopupMenu.PopupBaseMenuItem({activate: false, can_focus: false});
        const box = new St.BoxLayout({x_expand: true, style_class: 'btsync-offset'});
        box.add_child(new St.Label({text: 'Décalage', y_align: Clutter.ActorAlign.CENTER, x_expand: true}));
        const value = new St.Label({
            text: `${o.offset_ms > 0 ? '+' : ''}${Math.round(o.offset_ms * 10) / 10} ms`,
            y_align: Clutter.ActorAlign.CENTER, style_class: 'btsync-offset-value',
        });
        const button = (label, delta) => {
            const b = new St.Button({label, style_class: 'button btsync-offset-button', can_focus: true});
            b.connect('clicked', () => this._nudgeOffset(o.label, delta));
            return b;
        };
        box.add_child(button('−10', -10));
        box.add_child(button('−1', -1));
        box.add_child(value);
        box.add_child(button('+1', 1));
        box.add_child(button('+10', 10));
        item.add_child(box);
        return item;
    }

    _nudgeOffset(label, delta) {
        const current = this._held(`off:${label}`,
            (this._status?.outputs ?? []).find(o => o.label === label)?.offset_ms ?? 0);
        const next = Math.max(-500, Math.min(500, Math.round((current + delta) * 10) / 10));
        this._hold(`off:${label}`, next);
        this._sync();
        // Plusieurs clics rapides → une seule commande, avec la valeur finale.
        const old = this._offsetTimers.get(label);
        if (old)
            GLib.source_remove(old);
        this._offsetTimers.set(label, GLib.timeout_add(GLib.PRIORITY_DEFAULT, 400, () => {
            this._offsetTimers.delete(label);
            this._hold(`off:${label}`, next);
            this._command(['offset', label, String(next)]);
            return GLib.SOURCE_REMOVE;
        }));
    }

    /** Curseur de volume propre à une sortie (volume de son sink, indépendant des autres). */
    _volumeItem(sinkName) {
        const item = new PopupMenu.PopupBaseMenuItem({activate: false});
        item.add_child(new St.Icon({icon_name: 'audio-volume-medium-symbolic', style_class: 'popup-menu-icon'}));
        const max = this._mixer.get_vol_max_norm();
        const stream = () => this._mixer.get_sinks().find(s => s.get_name() === sinkName) ?? null;
        const st = stream();
        const slider = new Slider(st ? Math.min(1, st.volume / max) : 0);
        slider.x_expand = true;
        slider.reactive = st !== null;
        slider.connect('notify::value', () => {
            const s = stream();
            if (!s)
                return;
            s.volume = Math.round(slider.value * max);
            if (s.is_muted && slider.value > 0)
                s.change_is_muted(false);
            s.push_volume();
        });
        item.add_child(slider);
        return item;
    }

    destroy() {
        if (this._timer) {
            GLib.source_remove(this._timer);
            this._timer = 0;
        }
        for (const id of this._mixerIds)
            this._mixer.disconnect(id);
        this._mixerIds = [];
        this._calibrating?.force_exit();
        for (const t of this._offsetTimers.values())
            GLib.source_remove(t);
        this._offsetTimers.clear();
        super.destroy();
    }
});

const BtsyncIndicator = GObject.registerClass(
class BtsyncIndicator extends SystemIndicator {
    _init() {
        super._init();
        this.quickSettingsItems.push(new BtsyncToggle());
    }

    destroy() {
        this.quickSettingsItems.forEach(i => i.destroy());
        super.destroy();
    }
});

export default class BtsyncExtension extends Extension {
    enable() {
        this._indicator = new BtsyncIndicator();
        Main.panel.statusArea.quickSettings.addExternalIndicator(this._indicator);
    }

    disable() {
        this._indicator?.destroy();
        this._indicator = null;
    }
}
