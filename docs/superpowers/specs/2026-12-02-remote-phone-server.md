# Dockie Remote phone server

Date: 2026-12-02. Protocol: v1 as written in `docs/design.md` of jimkies/Dockie-Remote. This side matches it exactly.

## What it does

A Remote tab with an on/off switch (off by default, saved in `%LOCALAPPDATA%\Dockie\remote.json`). While on:

- A WebSocket server listens on `0.0.0.0:47821`, path `/v1` (anything else gets 404). Separate from the executor's localhost server on 47613.
- Windows' own mDNS (`DnsServiceRegister`) advertises `<COMPUTERNAME>._dockie._tcp.local` with TXT `v=1`.
- The tab shows the pairing QR `{"v":1,"host","port","token","name"}`, the PC's address, its Tailscale address if Tailscale runs, the token with Copy, and Reset pairing.

## Decisions

- Token: 24 random bytes, base64url (32 chars), stored DPAPI-encrypted like the sign-ins. Compared in constant time.
- First message must be `hello` within 10 s. Wrong token: close 4001. Any other message before hello: hang up. Wrong `v`: an `error` then close 1002.
- Reset pairing makes a new token and closes every connected phone with 4001, so the app shows "Pairing was reset on the PC".
- Turning Remote off closes phones with 1001 and removes the Bonjour record.
- `accounts` is rebuilt every ticker second and on every share change, and sent whenever it differs from the last one sent. State: `sharing` > `minimized` / `live` (from the window) > `offline` (not running). `snapshotAt` is the time of the last frame of a minimized window.
- Frames: the ticker's existing once-a-second capture also feeds the phones (480 px wide, JPEG 70) only while a phone is paired. A phone gets the newest frame of each account right after `welcome` (`snapshot` for minimized, `preview` otherwise).
- Share: one at a time across all phones; a new share replaces the old one. It lasts 5 minutes. A capture thread streams up to 15 fps at up to 1280 px wide, to the phone that asked only; that phone stops getting smaller previews of the same account so they don't flicker. It ends on `stopShare` from that phone, when that phone's socket closes, at the 5 minute mark, or when the window closes.
- A minimized window can't be captured, so sharing one restores it without focus (`SW_SHOWNOACTIVATE`) and minimizes it again afterwards, unless it has become the foreground window.
- `displayOff`: when every open window that drew before fails to capture for 5 seconds in a row. Sent once per change to off, and to phones that connect while it is off.
- Slow phones: frames keep only the newest per account; more than 256 queued control messages drops the phone. Silent for 45 s (the app pings every 15 s): dropped. At most 8 sockets.
- No Origin check (unlike the executor server): the phone's URLSession may send one, and the token guards access.

## Not verifiable here

Run on Jimmy's PC: Windows Firewall's first-run prompt, the Bonjour record showing in the app's PC list, capture of a share at 15 fps, and the restore-and-reminimize of a minimized window.
