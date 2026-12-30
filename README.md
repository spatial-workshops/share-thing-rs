# ShareThing for Linux

An app for sharing messages and files with people on the same local network. Computers connect to each other directly, with no server or account. It works together with [ShareThing for macOS](https://github.com/spatial-workshops/share-thing).

Made for Fedora Linux and Fedora Asahi Remix, on x86_64 and aarch64. Written in Rust with GTK 4.

## Build

```sh
git clone https://github.com/spatial-workshops/share-thing-rs.git
cd share-thing-rs
scripts/install-deps.sh
scripts/build.sh
scripts/install.sh
```

`scripts/install-deps.sh` installs Rust, GTK, and the other packages with `dnf`. `scripts/install.sh` installs the app in `~/.local`, for you only, and `scripts/install.sh --uninstall` removes it again. ShareThing then appears with your other apps.

To make a package that you can install on other computers with the same version of Fedora and the same kind of processor:

```sh
scripts/build-rpm.sh
sudo dnf install ./dist/sharething-*.rpm
```

Run the tests with `cargo test`.

## Set up the network

ShareThing uses TCP port 9999. Some editions of Fedora block it until you allow it:

```sh
sudo firewall-cmd --permanent --add-port=9999/tcp
sudo firewall-cmd --reload
```

Names like `mycomputer.local` need Avahi, which Fedora normally installs and starts. If they can't be found, check it with `systemctl status avahi-daemon`, and allow it through the firewall with `sudo firewall-cmd --permanent --add-service=mdns` followed by a reload. IP addresses work without Avahi.

## Use

1. Open ShareThing on both computers.
2. On one of them, click **+** at the top. Pick a Linux computer under **On your network**, or enter a name and an address: a hostname like `mycomputer.local`, or an IP address. A computer's hostname is shown in Settings.
3. On the other computer, click **Accept**.

Macs don't announce that they run ShareThing, so they aren't listed under **On your network**. Enter the hostname that the Mac shows in ShareThing > Settings, or add the Linux computer from the Mac.

To use another port, change it in Settings and have others add it to your address, as in `mycomputer.local:8888`.

Return sends a message, and Shift+Return starts a new line. Share files with the **+** next to the message field, by dropping them on the window, or by pasting them. Folders are sent as zip files. Click a file to open it with its usual app.

To change a message you sent, point at it and click **Edit**. You can change the text, and add or remove files. Return or **Done** applies the changes, and Escape or **Cancel** drops them. Both sides then see it marked as "Edited". **Delete** removes the message and its files from both computers, after asking. If the other person is offline, their copy changes when they're connected again.

To find something in a conversation, click the filter button above the message field. Type at least three characters to show only messages and file names that contain the text, and click kinds of content, such as **No attachments**, **Images** or **URLs**, to show only those. The **x** shows everything again, and so does hiding the filter bar.

| Keys | |
|---|---|
| Ctrl+N | Add a collaborator |
| Ctrl+F | Show or hide the filter bar |
| Ctrl+, | Settings |
| Ctrl+W | Close the window |
| Ctrl+Q | Quit |

ShareThing follows the light or dark style of the desktop, and shows a notification when a message arrives while you're in another app.

It keeps receiving when its window is closed. Click its icon in the panel, or open it again, to bring the window back. KDE Plasma shows the icon by itself. GNOME needs the [AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/) for it.

### Try it on one computer

Run a second copy with its own port and data, then add `localhost:9998` as a collaborator in the first:

```sh
sharething --port 9998 --data-folder /tmp/sharething-2
```

## How it works

| Folder | Contents |
|---|---|
| `core` | Identity, encryption, networking, discovery, and storage |
| `app` | The GTK app, and the Lexend font ([SIL Open Font License](app/fonts/Lexend-OFL.txt)) |
| `data` | The icon, the desktop entry, and the package |
| `interop` | Tests that connect this version to the code of the macOS app |
| `scripts` | Builds and tests |

- **The macOS app** and this one speak the same protocol. How conversations, edits, identity and encryption work is described in [its README](https://github.com/spatial-workshops/share-thing#how-it-works). A change to the protocol has to be made in both.
- **Discovery:** each Linux computer announces the service `_sharething._tcp` through Avahi, and looks for others. Anyone on the network can see the hostname and port. Hostnames that end in `.local` are looked up through Avahi too, so this doesn't depend on `nss-mdns`.
- **Encryption:** the handshake is specific to ShareThing and hasn't been independently reviewed.
- **Storage** is in `~/.local/share/sharething`, unencrypted unless your disk is. Shared files are copied there.
- **Long conversations:** only the rows near the visible part of a conversation have widgets.
- **Previews** come from `pdftocairo` (poppler-utils) for PDF files and `ffmpeg` for videos. Without them, those files show an icon.

The GitHub Actions workflow in `.github/workflows/ci.yml` runs the tests on Fedora for both processors, builds and installs the package, and uses the app on a virtual screen (`scripts/smoke-test.sh`). It also runs `scripts/interop-test.sh` on a Mac, against the current version of the macOS app.
