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

/**
 * Clic droit sur une ligne : fait apparaître (ou disparaître) le bouton « Masquer » de cette
 * ligne, au lieu d'activer la ligne. Un vrai menu contextuel dans les Paramètres rapides se
 * disputerait la souris avec eux.
 */
function revealOnRightClick(item, button) {
    item.connect('captured-event', (_a, ev) => {
        const type = ev.type();
        if ((type === Clutter.EventType.BUTTON_PRESS || type === Clutter.EventType.BUTTON_RELEASE) &&
            ev.get_button() === Clutter.BUTTON_SECONDARY) {
            if (type === Clutter.EventType.BUTTON_RELEASE) {
                button.visible = !button.visible;
                if (button.visible)
                    button.grab_key_focus();
            }
            return Clutter.EVENT_STOP;
        }
        return Clutter.EVENT_PROPAGATE;
    });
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
        this.menu.setHeader(ICON, 'btsync');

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

        // LE Audio : affiché seulement si le PC le gère. Activé = mode auto (LE Audio pour les
        // écouteurs qui le gèrent, classique pour les autres) ; désactivé = Bluetooth classique.
        this._le = stayOpen(new PopupMenu.PopupSwitchMenuItem('LE Audio', true));
        this._le.connect('toggled', (_i, on) => {
            const mode = on ? 'auto' : 'off';
            this._hold('le', mode);
            this._command(['le', mode]);
        });
        this.menu.addMenuItem(this._le);

        // Options (roue crantée) : réglages moins fréquents et sorties masquées.
        this._options = new PopupMenu.PopupSubMenuMenuItem('Options', true);
        this._options.icon.icon_name = 'emblem-system-symbolic';
        this.menu.addMenuItem(this._options);

        this._keepAlive = stayOpen(new PopupMenu.PopupSwitchMenuItem('Liaisons toujours actives', false));
        this._keepAlive.connect('toggled', (_i, on) => {
            this._hold('keepalive', on);
            this._command(['keepalive', on ? 'on' : 'off']);
        });
        this._options.menu.addMenuItem(this._keepAlive);

        this._manual = stayOpen(new PopupMenu.PopupSwitchMenuItem('Réglage manuel du décalage', !!this._prefs.manual_offset));
        this._manual.connect('toggled', (_i, on) => {
            this._prefs.manual_offset = on;
            saveUiPrefs(this._prefs);
            this._outputsSig = null;
            this._sync();
        });
        this._options.menu.addMenuItem(this._manual);

        this._calibrate = new PopupMenu.PopupImageMenuItem('Recalibrer…', 'audio-input-microphone-symbolic');
        this._calibrate.connect('activate', () => this._askCalibration());
        this._options.menu.addMenuItem(this._calibrate);

        // Codec de chaque sortie Bluetooth connectée (un profil A2DP par codec).
        this._codecSection = new PopupMenu.PopupMenuSection();
        this._options.menu.addMenuItem(this._codecSection);

        // Sorties masquées : cliquer sur l'une d'elles la réaffiche dans la liste.
        this._hiddenSection = new PopupMenu.PopupMenuSection();
        this._options.menu.addMenuItem(this._hiddenSection);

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
        const enabled = (this._status?.outputs ?? []).filter(o => o.enabled && o.sink);
        if (enabled.length < 2) {
            Main.notify('btsync', 'Il faut au moins deux sorties activées et connectées pour calibrer.');
            return;
        }
        const dialog = new ModalDialog.ModalDialog({styleClass: 'btsync-dialog'});
        dialog.contentLayout.add_child(new Dialog.MessageDialogContent({
            title: 'Recalibrer la synchro',
            description:
                `Sorties mesurées : ${enabled.map(o => o.name).join(', ')}.\n\n` +
                '• Sortez les écouteurs de vos oreilles et posez-les près du micro, comme les enceintes.\n' +
                '• Des « tchirps » vont jouer environ 20 secondes, à votre volume actuel.\n' +
                '• Le micro choisi ci-dessous écoute ; restez silencieux.\n\n' +
                'Si la mesure n’est pas fiable, rien n’est modifié.',
        }));
        // Choix du micro : sources du mixeur, sans les micros Bluetooth (mode appel HFP).
        const mics = this._mixer.get_sources()
            .filter(m => !m.get_name().startsWith('bluez_') && !m.get_name().endsWith('.monitor'));
        let mic = mics.find(m => m.get_name() === this._prefs.calib_mic) ??
            mics.find(m => m.get_name().startsWith('alsa_input.pci')) ?? mics[0] ?? null;
        if (mics.length > 1) {
            const box = new St.BoxLayout({orientation: Clutter.Orientation.VERTICAL, style_class: 'btsync-mics'});
            box.add_child(new St.Label({text: 'Micro utilisé pour la mesure :', style_class: 'btsync-mics-title'}));
            const buttons = [];
            for (const m of mics) {
                const b = new St.Button({
                    label: m.get_description() || m.get_name(),
                    style_class: 'button btsync-mic', toggle_mode: true, can_focus: true, x_expand: true,
                    checked: m === mic,
                });
                b.connect('clicked', () => {
                    mic = m;
                    for (const o of buttons)
                        o.checked = o === b;
                });
                buttons.push(b);
                box.add_child(b);
            }
            dialog.contentLayout.add_child(box);
        }
        dialog.addButton({label: 'Annuler', action: () => dialog.close(), key: Clutter.KEY_Escape});
        dialog.addButton({
            label: 'Lancer la mesure',
            default: true,
            action: () => {
                dialog.close();
                if (mic) {
                    this._prefs.calib_mic = mic.get_name();
                    saveUiPrefs(this._prefs);
                }
                this._runCalibration(mic?.get_name() ?? null);
            },
        });
        dialog.open();
    }

    _runCalibration(mic = null) {
        if (this._calibrating)
            return;
        const args = ['calibrate', '--apply', '--force', '--warmup', '8', '--reps', '8'];
        if (mic)
            args.push('--mic', mic);
        this._calibrating = runBtsync(args, (ok, out) => {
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
        this._options.visible = !!s;
        this._le.visible = !!s?.pc_le_audio;
        if (s?.pc_le_audio)
            this._le.setToggleState(this._held('le', s.le_mode || 'auto') !== 'off');
        this._calibrate.setSensitive(!this._calibrating);
        this._keepAlive.setToggleState(this._held('keepalive', !!s?.keep_alive));
        // Ligne d'aide seulement quand elle sert : tuile inactive, ou service arrêté.
        this._info.visible = !(s && this.checked);
        this._info.label.text = s
            ? 'Cliquez sur la tuile pour jouer sur toutes les sorties'
            : 'Le service se lance aussi automatiquement à la connexion s’il est installé.';

        // Reconstruire la liste seulement si elle a changé (sinon le menu ouvert clignote).
        const hidden = this._prefs.hidden ?? {};
        const sig = JSON.stringify([!!this._prefs.manual_offset, hidden, outs.map(o => [o.label, o.name, o.enabled, o.codec,
            (o.codecs ?? []).map(c => [c.profile, c.active]),
            Math.round(o.total_latency_ms ?? -1), Math.round(o.offset_ms ?? 0), o.latency_source])]);
        if (sig === this._outputsSig)
            return;
        this._outputs.removeAll();
        this._rebuildHidden(hidden);
        this._rebuildCodecs(outs);
        const visible = outs.filter(o => !(o.label in hidden));
        for (const o of visible) {
          try {
            const item = stayOpen(new PopupMenu.PopupSwitchMenuItem(o.name, o.enabled));
            const hide = new St.Button({
                label: 'Masquer', style_class: 'button btsync-hide-button', can_focus: true,
                y_align: Clutter.ActorAlign.CENTER, accessible_name: `Masquer ${o.name}`, visible: false,
            });
            hide.connect('clicked', () => this._hide(o));
            revealOnRightClick(item, hide);
            if (item._statusBin)
                item.insert_child_below(hide, item._statusBin);
            else
                item.add_child(hide);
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
        if (s && visible.length === 0) {
            this._outputs.addMenuItem(new PopupMenu.PopupMenuItem(
                outs.length ? 'Toutes les sorties sont masquées (voir Options)' : 'Aucune sortie détectée',
                {reactive: false}));
        }
    }

    /** Masque une sortie : elle quitte la liste, et le groupe pour ne pas jouer sans contrôle. */
    _hide(o) {
        this._prefs.hidden = {...this._prefs.hidden ?? {}, [o.label]: o.name};
        saveUiPrefs(this._prefs);
        if (this._held(`out:${o.label}`, o.enabled)) {
            this._hold(`out:${o.label}`, false);
            this._command(['disable', o.label]);
        }
        this._outputsSig = null;
        this._sync();
    }

    _unhide(label) {
        const hidden = {...this._prefs.hidden ?? {}};
        delete hidden[label];
        this._prefs.hidden = hidden;
        saveUiPrefs(this._prefs);
        this._outputsSig = null;
        this._sync();
    }

    /** Section « Codec Bluetooth » des Options : un choix par appareil qui en propose plusieurs. */
    _rebuildCodecs(outs) {
        this._codecSection.removeAll();
        const bt = outs.filter(o => (o.codecs ?? []).length > 1);
        for (const o of bt) {
            this._codecSection.addMenuItem(new PopupMenu.PopupSeparatorMenuItem(`Codec · ${o.name}`));
            const held = this._held(`codec:${o.label}`, o.codecs.find(c => c.active)?.profile ?? null);
            for (const c of o.codecs) {
                const item = clickStayOpen(new PopupMenu.PopupMenuItem(c.codec), () => {
                    if (c.profile === held)
                        return;
                    this._hold(`codec:${o.label}`, c.profile);
                    this._command(['codec', o.label, c.profile]);
                    this._outputsSig = null;
                    this._sync();
                });
                item.setOrnament(c.profile === held ? PopupMenu.Ornament.CHECK : PopupMenu.Ornament.NONE);
                this._codecSection.addMenuItem(item);
            }
        }
    }

    /** Section « Sorties masquées » des Options (vide et invisible s'il n'y en a pas). */
    _rebuildHidden(hidden) {
        this._hiddenSection.removeAll();
        const entries = Object.entries(hidden);
        if (entries.length === 0)
            return;
        this._hiddenSection.addMenuItem(new PopupMenu.PopupSeparatorMenuItem('Sorties masquées'));
        for (const [label, name] of entries) {
            const item = clickStayOpen(new PopupMenu.PopupImageMenuItem(name, 'view-reveal-symbolic'),
                () => this._unhide(label));
            item.accessible_name = `Afficher ${name}`;
            this._hiddenSection.addMenuItem(item);
        }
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
