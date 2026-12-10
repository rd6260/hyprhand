# uinput setup

hyprhand creates virtual input devices (keyboard, mouse, touchpad, gamepad) through
`/dev/uinput`. By default only root can open it, so give your user access once.

## 1. Load the module at boot

```sh
echo uinput | sudo tee /etc/modules-load.d/uinput.conf
sudo modprobe uinput
```

## 2. Let the `input` group open it

```sh
echo 'KERNEL=="uinput", GROUP="input", MODE="0660"' | sudo tee /etc/udev/rules.d/99-uinput.rules
sudo udevadm control --reload
sudo udevadm trigger
```

## 3. Join the `input` group

```sh
sudo usermod -aG input "$USER"
```

Log out and back in (or reboot) so the new group applies.

## 4. Check it

```sh
ls -l /dev/uinput      # crw-rw---- 1 root input ...
id -nG | grep -w input # prints your groups if you're in input
hyprhand restart
hyprhand log | grep -i "virtual HID"
```

The log should say `Created virtual HID device (hyprhand-input)`.

## Troubleshooting

| Symptom | Fix |
|---|---|
| Log says `Cannot create virtual HID device ... /dev/uinput access required` | Redo steps 2 and 3, then log out and back in |
| The trackpad page says "Remote input unavailable" | Same as above; restart hyprhand afterwards |
| `/dev/uinput` doesn't exist | Run `sudo modprobe uinput` |
| `/dev/uinput` is still `root root` | Run `sudo udevadm trigger`, or reboot |
| `id -nG` doesn't list `input` | You haven't logged out since step 3 |

> [!NOTE]
> Anyone in the `input` group can read and inject input on this machine. Only add users you trust.
