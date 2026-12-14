# btsync

Joue le son du PC sur plusieurs sorties audio **en même temps et synchronisées** sous Linux
(PipeWire + BlueZ) : écouteurs et enceintes Bluetooth, écouteurs USB, prise jack.

Chaque sortie a une latence différente (un casque Bluetooth AAC ≈ 190 ms, une enceinte SBC
≈ 145 ms, un casque USB ≈ 30 ms). btsync retarde les plus rapides pour que tout le monde joue
au même instant, et annonce la latence totale aux lecteurs vidéo pour que l'image suive.

## Fonctionnement

- **`btsync daemon`** (service utilisateur `btsyncd`) : surveille PipeWire et BlueZ, crée un
  sink commun « btsync » et un nœud de retard par sortie, recalcule les retards quand un
  appareil arrive, part ou change de codec.
- **Latence de chaque sortie**, de la plus sûre à la moins sûre : filaire, LE Audio
  (Presentation Delay), Delay Report, valeur calibrée, estimation PipeWire.
- **`btsync calibrate`** : mesure acoustique au micro interne (un chirp par sortie), en dernier
  recours, enregistrée par modèle d'appareil et par codec.
- **LE Audio** : `btsync le auto|force|off`. En automatique, les écouteurs passent en LE Audio
  si le PC (Bluetooth ≥ 5.2) et les écouteurs le gèrent.
- **Extension GNOME Shell** (`gnome-extension/btsync@local`, GNOME 50) : tuile des Paramètres
  rapides — choix des sorties, volume et décalage par appareil, maintien des liaisons,
  mode LE Audio, recalibration.

## Installation

```bash
cargo build --release
install -m755 target/release/btsync ~/.local/bin/btsync
cp packaging/btsyncd.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now btsyncd
cp -r gnome-extension/btsync@local ~/.local/share/gnome-shell/extensions/
gnome-extensions enable btsync@local   # effectif à la prochaine ouverture de session
```

## Commandes

```
btsync                 # diagnostic Bluetooth / LE Audio
btsync status          # état du service et des sorties
btsync outputs         # sorties disponibles
btsync enable|disable SORTIE
btsync offset SORTIE MS
btsync codec SORTIE CODEC  # Bluetooth : SBC, SBC-XQ, AAC… selon l'appareil
btsync keepalive on|off
btsync le auto|force|off
btsync calibrate [--apply]
```

## Limites connues

- Certains écouteurs (Galaxy Buds2 Pro) font varier leur latence de ±10 ms : synchro
  « approximative ».
- Sans Delay Report ni LE Audio, la latence réelle d'un appareil Bluetooth n'est connue que
  par mesure (micro) ou réglage manuel.
- Le support LE Audio n'a pas encore été testé sur du matériel compatible.
