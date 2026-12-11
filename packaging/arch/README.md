# Arch Linux (x86_64)

## Install

Download `neomist-<version>-linux-x86_64.pkg.tar.zst` from
[GitHub Releases](https://github.com/stigmergic-org/neomist/releases). Install the file with
`sudo pacman -U ./neomist-<version>-linux-x86_64.pkg.tar.zst`, replacing `<version>` with the
downloaded version.

- Use a desktop session with a tray and a running Polkit authentication agent.
- Configure the host to use `systemd-resolved` for DNS. Installing `systemd` alone does not do this.
  Follow the [ArchWiki setup guide](https://wiki.archlinux.org/title/Systemd-resolved) for your
  network manager. NeoMist adds routing for `.eth` and `.wei`; it does not switch your host to
  `systemd-resolved`.
- Start NeoMist from the application menu as your normal user. Approve the first-run prompt to
  configure DNS and certificate trust and to grant `/usr/bin/neomist` access to port 443. The
  application may relaunch after this step. An upgrade that replaces the binary may prompt again.
- To uninstall, quit NeoMist and run `neomist system uninstall --yes` as your normal user to clean up
  DNS configuration and CA trust, then run `sudo pacman -R neomist`. The pacman package itself does
  not manage these first-run changes.

## Build

Use an x86_64 Arch host with `base-devel` and Git, and build as a non-root user:

```bash
# Current checkout, including uncommitted non-ignored files
scripts/build-arch.sh --local

# After checking out the v<version> tag that matches Cargo.toml
scripts/build-arch.sh --tag
```

For a build from GitHub's upstream tag archive rather than a local Git archive, pass the trusted
SHA-256 of that exact archive to `scripts/build-arch.sh --release-sha256 SHA256`. The wrapper
populates the version and checksum in `PKGBUILD`; the in-tree recipe is not a standalone AUR
submission.

By default the build uses `makepkg --syncdeps` and runs the Rust test suite. `--skip-syncdeps` uses
already-installed dependencies; `--lint` also runs `namcap`. The output is
`dist/neomist-<version>-linux-x86_64.pkg.tar.zst`. The recipe disables makepkg LTO and links against
system OpenSSL 3 and zstd to avoid linker issues with Rust dependencies that include native code.
Arch's default OpenSSL 4 is not supported by the version of `openssl-sys` in `Cargo.lock`.

## Release validation

CI builds the tagged source and checks that the package installs, starts with `--help`, and can be
removed in a fresh Arch container. Before announcing Arch support, install the release candidate on
a real Arch desktop and verify the tray, Polkit approval, `.eth` and `.wei` DNS and HTTPS, upgrading
with port 443 enabled, and DNS and CA cleanup on uninstall.
