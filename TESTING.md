// DEMO: comment to test <leader>gD
# rustpods: live test checklist (AirPods Pro 3)

Upstream EarPort was only tested on AirPods Pro 2, so a "fail" may also be a Pro 3 difference.
Mark each line ✅ / ❌ and keep the logs of any ❌.

## 0. Setup (≈5 min)
```bash
cd ~/RUSTPODS && cargo test            # everything green
./install.sh                           # user-local: ~/.local/bin/rustpods + unit + D-Bus file, starts nothing
systemctl --user disable --now librepods.service    # same AirPods channel; only one may own it
systemctl --user daemon-reload
```
Terminal 1, logs: `RUST_LOG=debug ~/.local/bin/rustpods` (foreground run, easier to watch than the unit).
Terminal 2, state: `watch -n1 /usr/bin/python3 ~/src/earport-hyprland/earport-hypr.py status`

Undo at any time: Ctrl+C, then `systemctl --user enable --now librepods.service`.

## 1. Basics
- [ ] Daemon starts, logs the bus name, no panic
- [ ] Connect the AirPods (bluetui or right-click the Waybar icon) → log shows L2CAP connected + handshake
- [ ] `Connected=true`, `DeviceModel` = AirPods Pro 3, the name is right
- [ ] Battery L / R / case match the iPhone widget (±5 %)
- [ ] `ListeningTimeRemaining` becomes > 0 after a few minutes of listening

## 2. Controls
- [ ] `earport-hypr.py anc anc|transparency|adaptive|off` → you hear each mode switch
- [ ] Long-press the stem → `NoiseControlMode` follows
- [ ] `earport-hypr.py cycle` steps through the modes
- [ ] Conversation Awareness: `earport-hypr.py set ca on`, talk → `SpeakingChanged` / volume dips

## 3. Ear detection and media
- [ ] Play music (Spotify/browser), take one pod out → pauses; put it back → resumes
- [ ] `earpause 2`: pauses only when both are out
- [ ] Stem ×2 → next track, ×3 → previous (`set stemtracks on`)
- [ ] During a call/recording (e.g. `pw-record /dev/null`), one press → mic mute toggles

## 4. Connection life cycle
- [ ] Put both in the case + close → clean disconnect, no crash, `Connected=false`
- [ ] Open the case near the PC → `NearbyBattery` filled with `LidOpen=true` (proximity card)
- [ ] `set autoconnect on`, take them out of the case → connects by itself
- [ ] Out of range and back → reconnects, daemon stays up

## 5. Experimental
- [ ] `set hdmic on` → a "<name> (HD)" input appears in `wpctl status`; record → clear audio while playback stays high quality
- [ ] `set handoff on` + iPhone: play on the iPhone → PC pauses; play on the PC → AirPods come back
- [ ] Settings › Power / `upower -d` show the AirPods battery (BlueZ battery provider)

## 6. Unit + Waybar
- [ ] `systemctl --user start rustpods` instead of the foreground run → same behaviour
- [ ] Waybar glue (`~/src/earport-hyprland/INSTALL.md` step 3) shows `󰋋 L.. R..`

## If something fails
`journalctl --user -u rustpods -b` (or the terminal-1 output) + what you did, and the same step
with upstream C EarPort if you want to check whether it's a port bug or a Pro 3 quirk.
