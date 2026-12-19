#!/usr/bin/env bash
# Bindle helper menu: install build tools, compile, install, uninstall,
# package a distribution, clean up build files.
set -u

APP_ID="no.oyzmo.Bindle"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# Build outside the source tree (works around network/FUSE-mounted checkouts).
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/bindle/build}"

BIN_DIR="$HOME/.local/bin"
DESKTOP_DIR="$HOME/.local/share/applications"
ICON_DIR="$HOME/.local/share/icons/hicolor/scalable/apps"
SYMBOLIC_DIR="$HOME/.local/share/icons/hicolor/symbolic/apps"
# Same layout the Flatpak uses (/app/share/licenses/$FLATPAK_ID): the GPL
# licence and the third-party attribution notices must travel with the app.
LICENSE_DIR="$HOME/.local/share/licenses/$APP_ID"
# The TextPack MIME type, so .textpack files are not taken for plain zips.
MIME_DIR="$HOME/.local/share/mime"
FLATPAK_REF="https://flatpak.oyzmo.no/bindle.flatpakref"

bold() { printf '\033[1m%s\033[0m\n' "$*"; }
ok()   { printf '\033[32m✔ %s\033[0m\n' "$*"; }
err()  { printf '\033[31m✘ %s\033[0m\n' "$*"; }

install_tools() {
    bold "Installing build tools…"
    if command -v dnf >/dev/null; then
        sudo dnf install -y cargo rust gcc pkgconf-pkg-config gtk4-devel libadwaita-devel
    elif command -v apt >/dev/null; then
        sudo apt update && sudo apt install -y cargo rustc gcc pkg-config libgtk-4-dev libadwaita-1-dev
    elif command -v pacman >/dev/null; then
        sudo pacman -S --needed rust gcc pkgconf gtk4 libadwaita
    elif command -v zypper >/dev/null; then
        sudo zypper install -y cargo rust gcc pkg-config gtk4-devel libadwaita-devel
    else
        err "No supported package manager found (dnf/apt/pacman/zypper)."
        err "Install manually: rust/cargo, gcc, pkg-config, GTK4 + Libadwaita dev headers."
        return 1
    fi
    ok "Build tools installed."
}

compile_app() {
    bold "Compiling Bindle (release)…"
    if ! command -v cargo >/dev/null; then
        err "cargo not found — run option 1 first."
        return 1
    fi
    if (cd "$SCRIPT_DIR" && cargo build --release); then
        ok "Built $CARGO_TARGET_DIR/release/bindle"
    else
        err "Build failed."
        return 1
    fi
}

install_app() {
    local binary="$CARGO_TARGET_DIR/release/bindle"
    # Always (re)compile so option 3 also updates an existing installation;
    # cargo is incremental, so this is a no-op when nothing changed.
    compile_app || return 1
    bold "Installing to your GNOME desktop…"
    mkdir -p "$BIN_DIR" "$DESKTOP_DIR" "$ICON_DIR" "$SYMBOLIC_DIR" "$LICENSE_DIR"
    install -m 755 "$binary" "$BIN_DIR/bindle"
    install -m 644 "$SCRIPT_DIR/LICENSE" "$LICENSE_DIR/LICENSE"
    install -m 644 "$SCRIPT_DIR/THIRD-PARTY.md" "$LICENSE_DIR/THIRD-PARTY.md"
    install -m 644 "$SCRIPT_DIR/data/$APP_ID.svg" "$ICON_DIR/$APP_ID.svg"
    install -m 644 "$SCRIPT_DIR/data/$APP_ID-symbolic.svg" "$SYMBOLIC_DIR/$APP_ID-symbolic.svg"
    # Use an absolute Exec path so it works even if ~/.local/bin is not in PATH.
    sed "s|^Exec=bindle|Exec=$BIN_DIR/bindle|" \
        "$SCRIPT_DIR/data/$APP_ID.desktop" > "$DESKTOP_DIR/$APP_ID.desktop"
    chmod 644 "$DESKTOP_DIR/$APP_ID.desktop"
    command -v update-desktop-database >/dev/null && update-desktop-database "$DESKTOP_DIR" 2>/dev/null
    command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -f -t "$HOME/.local/share/icons/hicolor" 2>/dev/null
    install -Dm644 "$SCRIPT_DIR/data/$APP_ID.mime.xml" "$MIME_DIR/packages/$APP_ID.xml"
    command -v update-mime-database >/dev/null && update-mime-database "$MIME_DIR" 2>/dev/null
    ok "Installed. Find “Bindle” in your app grid (log out/in if it does not appear)."
    echo "  GPL licence and third-party notices: $LICENSE_DIR"
}

templates_dir() {
    xdg-user-dir TEMPLATES 2>/dev/null || echo "$HOME/Templates"
}

install_template() {
    local dir
    dir="$(templates_dir)"
    bold "Installing file-manager template…"
    mkdir -p "$dir"
    install -m 644 "$SCRIPT_DIR/data/Markdown file.md" "$dir/Markdown file.md"
    ok "Right-click in Files → New Document → “Markdown file”."
}

remove_template() {
    rm -f "$(templates_dir)/Markdown file.md"
    ok "Template removed."
}

# Everything a release consists of, in one folder: the source zip (source.sh)
# and the flatpak bundle (buildflatpak.sh). Both scripts honour BINDLE_OUT_DIR,
# so they write straight into dist/ instead of littering the checkout root.
make_distribution() {
    local dist="$SCRIPT_DIR/dist"
    local version failed=0
    version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$SCRIPT_DIR/Cargo.toml" | head -1)"
    bold "Making distribution for Bindle ${version:-unknown} → dist/"
    mkdir -p "$dist" || return 1

    if [ -x "$SCRIPT_DIR/source.sh" ]; then
        BINDLE_OUT_DIR="$dist" "$SCRIPT_DIR/source.sh" || failed=1
    else
        err "source.sh not found — skipping the source zip."
        failed=1
    fi

    # buildflatpak.sh is dev tooling and is not part of the source zip, so a
    # checkout unpacked from a release simply has no flatpak step.
    if [ -x "$SCRIPT_DIR/buildflatpak.sh" ]; then
        BINDLE_OUT_DIR="$dist" "$SCRIPT_DIR/buildflatpak.sh" || failed=1
    else
        err "buildflatpak.sh not found — skipping the flatpak bundle."
        failed=1
    fi

    echo
    bold "dist/ now holds:"
    ls -lh "$dist" | tail -n +2 | sed 's/^/  /'
    if [ "$failed" = 0 ]; then
        ok "Distribution ready in $dist"
        # Marks the version as released, so the next bump.sh starts a new
        # changelog entry instead of renaming this one (dist/ may be cleared).
        if ! git -C "$SCRIPT_DIR" rev-parse -q --verify "refs/tags/v$version" >/dev/null; then
            git -C "$SCRIPT_DIR" tag -a "v$version" -m "Bindle $version" \
                && ok "Tagged v$version." || err "Could not tag v$version — bump.sh will treat it as unreleased."
        fi
    else
        err "Distribution incomplete (see above)."
        return 1
    fi
}

# Throw-away build output only. Nothing here is a release artifact: dist/, the
# installed app and ~/.config/bindle are all left alone.
cleanup_build() {
    local targets=(
        "$SCRIPT_DIR/build-dir"          # flatpak-builder work tree
        "$SCRIPT_DIR/repo"               # local ostree repo the bundle is cut from
        "$SCRIPT_DIR/.flatpak-builder"   # flatpak-builder download/ccache
        "$SCRIPT_DIR/target"             # cargo, when built without CARGO_TARGET_DIR
        "$CARGO_TARGET_DIR"              # cargo, the usual location on this machine
        "$HOME/.cache/bindle/source"     # source.sh staging (left behind on failure)
        "$HOME/.cache/bindle/gtkinit"    # cargo target dir used by GTK test runs
    )
    local present=() t
    for t in "${targets[@]}"; do
        [ -e "$t" ] && present+=("$t")
    done
    if [ "${#present[@]}" = 0 ]; then
        ok "Nothing to clean."
        return 0
    fi

    bold "These build directories will be deleted:"
    for t in "${present[@]}"; do
        printf '  %s  (%s)\n' "$t" "$(du -sh "$t" 2>/dev/null | cut -f1)"
    done
    echo "  (dist/, the installed app and ~/.config/bindle are not touched.)"
    read -rp "Delete them? [y/N] " confirm
    case "$confirm" in
        y|Y)
            for t in "${present[@]}"; do
                rm -rf "$t" || err "could not remove $t"
            done
            ok "Build files removed. The next compile starts from scratch."
            ;;
        *) echo "Cancelled." ;;
    esac
}

# Maintainer only: dev/ is not in the source zip, so the menu shows this step
# only in a checkout that has both scripts. GitHub gets the filtered copy of
# master first (the release is tagged there), then the dist/ files; the release
# script shows the notes and asks before publishing.
github_scripts() {
    [ -x "$SCRIPT_DIR/dev/push-github.sh" ] && [ -x "$SCRIPT_DIR/dev/release-github.sh" ]
}

release_github() {
    bold "Pushing master to GitHub…"
    "$SCRIPT_DIR/dev/push-github.sh" || { err "Push failed — nothing released."; return 1; }
    "$SCRIPT_DIR/dev/release-github.sh"
}

current_version() {
    sed -n 's/^version = "\(.*\)"/\1/p' "$SCRIPT_DIR/Cargo.toml" | head -1
}

# bump.sh plus a commit of just the files it touches, so the release steps
# after it (which clone master) see the new version.
bump_version() {
    local level notes=() note
    echo "  Now at $(current_version)."
    read -rp "Bump which part? [p]atch (fixes) / [m]inor (features) / ma[j]or: " level
    case "$level" in
        p|P|patch) level=patch ;;
        m|M|minor) level=minor ;;
        j|J|major) level=major ;;
        *) echo "  Cancelled."; return 0 ;;
    esac
    echo "  What changed? One short line per note; an empty line ends."
    while read -rp "  note: " note && [ -n "$note" ]; do
        notes+=("$note")
    done
    [ ${#notes[@]} -gt 0 ] || { err "At least one note is needed."; return 1; }
    "$SCRIPT_DIR/bump.sh" "$level" "${notes[@]}" || return 1
    git -C "$SCRIPT_DIR" commit -q -m "Bindle $(current_version)" -- \
        Cargo.toml Cargo.lock README.md data/$APP_ID.metainfo.xml \
        && ok "Committed Bindle $(current_version)."
}

# The oyzmo Flatpak site that buildflatpak.sh publishes into; pushing it to
# GitHub is what makes the update appear in GNOME Software. It lives in the
# root of the shared code folder: /mnt/mycode on the VM, ~/Code on the desktop
# (the same share), told apart by where this script is. FLATPAK_SITE overrides.
case "$SCRIPT_DIR/" in
    /mnt/mycode/*)   FLATPAK_SITE="${FLATPAK_SITE:-/mnt/mycode/flatpak}" ;;
    "$HOME"/Code/*)  FLATPAK_SITE="${FLATPAK_SITE:-$HOME/Code/flatpak}" ;;
    *)               FLATPAK_SITE="${FLATPAK_SITE:-}" ;;
esac

publish_flatpak() {
    if [ ! -x "$FLATPAK_SITE/tools/push.sh" ]; then
        err "No oyzmo Flatpak site here (looked for /mnt/mycode/flatpak or ~/Code/flatpak)."
        return 1
    fi
    "$FLATPAK_SITE/tools/push.sh"
}

# Everything after the bump: dist/ (which also publishes into the Flatpak
# site), NAS backup, flatpak.oyzmo.no, GitHub release.
full_release() {
    if ! git -C "$SCRIPT_DIR" diff --quiet HEAD; then
        err "There are uncommitted changes — commit them first, a release is built from master."
        return 1
    fi
    bold "Full release of Bindle $(current_version)"
    make_distribution || { err "Stopped: the distribution failed."; return 1; }
    bold "Backing up to the NAS…"
    git -C "$SCRIPT_DIR" push -q --follow-tags nas master || err "NAS push failed — continuing."
    publish_flatpak || err "flatpak.oyzmo.no was not updated."
    if github_scripts; then
        release_github || err "The GitHub release failed (see above)."
    fi
}

# Without a release: master to the NAS and (filtered) to GitHub, so the
# GitHub page shows the current README and screenshot. No tag, no dist/.
update_github() {
    if ! git -C "$SCRIPT_DIR" diff --quiet HEAD; then
        err "There are uncommitted changes — commit them first, GitHub gets master."
        return 1
    fi
    bold "Backing up to the NAS…"
    git -C "$SCRIPT_DIR" push -q nas master || err "NAS push failed — continuing."
    bold "Pushing master to GitHub (no release)…"
    "$SCRIPT_DIR/dev/push-github.sh" && ok "GitHub page updated."
}

# Exports the signing key into a private repo on the NAS (the site's
# tools/backup-key.sh, shared with the other apps' menus).
backup_key() {
    [ -x "$FLATPAK_SITE/tools/backup-key.sh" ] || { err "No oyzmo Flatpak site here."; return 1; }
    "$FLATPAK_SITE/tools/backup-key.sh"
}

uninstall_app() {
    bold "Uninstalling Bindle…"
    rm -f "$BIN_DIR/bindle" "$DESKTOP_DIR/$APP_ID.desktop" "$ICON_DIR/$APP_ID.svg" \
          "$SYMBOLIC_DIR/$APP_ID-symbolic.svg" \
          "$LICENSE_DIR/LICENSE" "$LICENSE_DIR/THIRD-PARTY.md"
    rmdir "$LICENSE_DIR" 2>/dev/null
    if [ -f "$MIME_DIR/packages/$APP_ID.xml" ]; then
        rm -f "$MIME_DIR/packages/$APP_ID.xml"
        command -v update-mime-database >/dev/null && update-mime-database "$MIME_DIR" 2>/dev/null
    fi
    command -v update-desktop-database >/dev/null && update-desktop-database "$DESKTOP_DIR" 2>/dev/null
    ok "Removed binary, desktop entry and icon."
    echo "  (Settings in ~/.config/bindle are kept; delete that folder to remove them.)"
}

# Install from flatpak.oyzmo.no, the way anyone else gets it: the remote is
# added with its signing key, and GNOME Software keeps it up to date.
install_flatpak() {
    command -v flatpak >/dev/null || { err "flatpak not found."; return 1; }
    local scope
    for scope in user system; do
        if flatpak info --"$scope" "$APP_ID" >/dev/null 2>&1; then
            echo "  Already installed ($scope), from $(flatpak info --"$scope" "$APP_ID" | sed -n 's/^ *Origin: //p')."
            echo "  Update with: flatpak update $APP_ID  — or use 10 to swap in the newest bundle from dist/."
            return 0
        fi
    done
    bold "Installing Bindle from flatpak.oyzmo.no…"
    if flatpak install --user -y --noninteractive --from "$FLATPAK_REF"; then
        ok "Installed $(flatpak info --user "$APP_ID" | sed -n 's/^ *Version: //p'). Updates arrive through GNOME Software."
    else
        err "Install failed."
        return 1
    fi
}

# Uninstalling keeps the app's data (~/.var/app/$APP_ID).
uninstall_flatpak() {
    command -v flatpak >/dev/null || { err "flatpak not found."; return 1; }
    local scope removed=0
    for scope in user system; do
        if flatpak info --"$scope" "$APP_ID" >/dev/null 2>&1; then
            flatpak uninstall --"$scope" -y --noninteractive "$APP_ID" || { err "Uninstall ($scope) failed."; return 1; }
            removed=1
        fi
    done
    [ "$removed" -eq 1 ] && ok "Flatpak removed (settings in ~/.var/app/$APP_ID are kept)." || echo "  The flatpak is not installed."
}

# Swap an installed Bindle flatpak for the newest bundle in dist/ (or next to
# this script, where buildflatpak.sh puts it by default). GNOME Software only
# offers "Open" for a bundle of an app that is already installed, so a newer
# bundle never replaces the old one by double-clicking. Uninstalling keeps the
# app's data (~/.var/app/$APP_ID).
reinstall_flatpak() {
    if ! command -v flatpak >/dev/null; then
        err "flatpak not found."
        return 1
    fi
    local bundle
    local f
    # Newest by file name — the folder path may hold dashes of its own.
    bundle="$(for f in "$SCRIPT_DIR"/dist/bindle-*.flatpak "$SCRIPT_DIR"/bindle-*.flatpak; do
        [ -f "$f" ] && printf '%s\t%s\n' "$(basename "$f")" "$f"
    done | sort -V | tail -1 | cut -f2-)"
    if [ -z "$bundle" ]; then
        err "No bindle-*.flatpak found in dist/ — make one with option 7 first."
        return 1
    fi
    # Installed per user, system-wide (what Software does) or both; a copy
    # left in the other one would keep shadowing the new install.
    local scope found=() version
    for scope in user system; do
        version="$(flatpak info --"$scope" "$APP_ID" 2>/dev/null | sed -n 's/^ *Version: //p')"
        if flatpak info --"$scope" "$APP_ID" >/dev/null 2>&1; then
            found+=("$scope")
            echo "  Installed ($scope): ${version:-unknown version}"
        fi
    done
    [ ${#found[@]} -eq 0 ] && echo "  Not installed yet."
    echo "  New:  $(basename "$bundle")"
    read -rp "Uninstall the old and install this one? [y/N] " answer
    [[ "$answer" == [yY]* ]] || { echo "  Cancelled."; return 0; }
    for scope in "${found[@]}"; do
        bold "Uninstalling ($scope)…"
        flatpak uninstall --"$scope" -y --noninteractive "$APP_ID" || { err "Uninstall failed."; return 1; }
    done
    # Back where it was; a first install goes per user, no password needed.
    scope="user"
    [ ${#found[@]} -eq 1 ] && scope="${found[0]}"
    bold "Installing $(basename "$bundle") ($scope)…"
    if flatpak install --"$scope" -y --noninteractive "$bundle"; then
        ok "Installed $(flatpak info --"$scope" "$APP_ID" | sed -n 's/^ *Version: //p')."
    else
        err "Install failed."
        return 1
    fi
}

while true; do
    echo
    bold "── Bindle ───────────────────────────────"
    echo "  1) Install tools needed to compile"
    echo "  2) Compile"
    echo "  3) Install on this GNOME desktop"
    echo "  4) Uninstall"
    echo "  5) Install “New Document” template (Files right-click)"
    echo "  6) Remove template"
    echo "  8) Cleanup (delete temporary build files)"
    bold "── Flatpak ──────────────────────────────"
    echo " 15) Install flatpak (from flatpak.oyzmo.no, updates via GNOME Software)"
    echo " 10) Replace installed flatpak with the newest one (from dist/)"
    echo " 16) Uninstall flatpak (keeps settings)"
    bold "── Release (in this order) ──────────────"
    echo " 11) Bump version (asks for notes, commits)"
    echo " 13) Full release: 7 → NAS → 12 → 9 in one go"
    echo "     or step by step:"
    echo "  7)   Make distribution (source zip + flatpak → dist/ and the Flatpak site)"
    echo " 12)   Publish flatpak updates (flatpak.oyzmo.no → GNOME Software)"
    github_scripts && echo "  9)   Release newest version on GitHub (from dist/)"
    github_scripts && echo " 17) Update GitHub page only (NAS + push master, no release)"
    echo " 14) Back up the flatpak signing key to the NAS (after the key changes)"
    echo "  q) Quit"
    read -rp "Choose: " choice || { echo; exit 0; }  # Ctrl+D quits
    case "$choice" in
        1) install_tools ;;
        2) compile_app ;;
        3) install_app ;;
        4) uninstall_app ;;
        5) install_template ;;
        6) remove_template ;;
        7) make_distribution ;;
        8) cleanup_build ;;
        9) if github_scripts; then release_github; else err "Unknown choice."; fi ;;
        10) reinstall_flatpak ;;
        11) bump_version ;;
        12) publish_flatpak ;;
        13) full_release ;;
        14) backup_key ;;
        15) install_flatpak ;;
        16) uninstall_flatpak ;;
        17) if github_scripts; then update_github; else err "Unknown choice."; fi ;;
        q|Q) exit 0 ;;
        *) err "Unknown choice." ;;
    esac
done
