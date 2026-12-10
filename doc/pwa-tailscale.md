# PWA over Tailscale

The PWA needs HTTPS. Browsers only install a PWA, register the share target and keep
hyprhand's login cookie on a secure origin. [Tailscale Serve](https://tailscale.com/kb/1312/serve)
gives you HTTPS with a real certificate on your tailnet. hyprhand itself stays on `127.0.0.1`.

## 1. Join both devices to your tailnet

On the PC:

```sh
sudo systemctl enable --now tailscaled
sudo tailscale up
```

On the phone, install the Tailscale app and sign in to the same account.

## 2. Turn on HTTPS for the tailnet

In the [admin console](https://login.tailscale.com/admin/dns), enable **MagicDNS** and
**HTTPS Certificates**.

## 3. Serve hyprhand

Leave `server.bind` at its default of `127.0.0.1`, then:

```sh
hyprhand start
sudo tailscale set --operator="$USER"   # once, so serve works without sudo
tailscale serve --bg 8765
```

`--bg` keeps the proxy running across reboots. Check it and get the URL:

```sh
tailscale serve status   # https://<machine>.<tailnet>.ts.net -> http://127.0.0.1:8765
```

## 4. Install on the phone

Open `https://<machine>.<tailnet>.ts.net` and log in with your PIN. Then:

- **Android (Chrome):** ⋮ menu → **Install app**
- **iOS (Safari):** Share → **Add to Home Screen**

## Troubleshooting

| Symptom | Fix |
|---|---|
| The first load hangs or shows a certificate error | The certificate is still being issued; wait a few seconds and reload |
| No **Install** option, or login keeps bouncing back | You're on `http://` or an IP address; use the `https://…ts.net` URL |
| `502 Bad Gateway` | hyprhand isn't running: `hyprhand status`, then `hyprhand start` |
| The page doesn't load at all | Tailscale is off on the phone, or the PC is offline in the Tailscale app |
| `serve` says HTTPS is disabled | Redo step 2 |

To stop serving: `tailscale serve --https=443 off`.
