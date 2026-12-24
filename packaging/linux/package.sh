#!/usr/bin/env bash
# Packs target/release/db-manager into dist/:
#   db-manager-<version>-linux-x64.AppImage   runs anywhere, nothing to install
#   db-manager-<version>-linux-x64.tar.gz     bin/ and share/, for ~/.local or /usr/local
#   db-manager_<version>_amd64.deb            Debian, Ubuntu
#   db-manager-<version>-1.x86_64.rpm         Fedora, openSUSE
# The oldest system that the
# packages run on is the one that the program was built on.
set -euo pipefail
cd "$(dirname "$0")/../.."
export LC_ALL=C

# Without `file`, rpmbuild leaves out the libraries that the program needs.
for tool in curl dpkg-deb file mksquashfs objdump rpmbuild strip; do
    command -v $tool > /dev/null || { echo "$tool is missing" >&2; exit 1; }
done

id=io.github.j_loewen.DbManager
# Pinned: this program is in front of every AppImage.
runtime_url=https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
runtime_sha=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d

binary=${BINARY:-target/release/db-manager}
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)
[ -n "$version" ] || { echo "no version in Cargo.toml" >&2; exit 1; }
# In .deb and .rpm, "~" sorts a prerelease before the release.
package_version=${version/-/\~}
description="Browse, query and edit SQLite, SQL Server, Oracle, PostgreSQL, MySQL and MariaDB."

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p dist

# What every package holds, below its prefix.
tree=$work/tree
install -Dm755 "$binary" "$tree/bin/db-manager"
strip --strip-unneeded "$tree/bin/db-manager"
install -Dm644 packaging/linux/$id.desktop "$tree/share/applications/$id.desktop"
install -Dm644 crates/app/ui/app-icon.svg "$tree/share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 packaging/linux/$id.png "$tree/share/icons/hicolor/256x256/apps/$id.png"
install -Dm644 LICENSE "$tree/share/licenses/db-manager/LICENSE"
install -d "$tree/share/metainfo"
sed "s/@VERSION@/${version/-/\~}/; s/@DATE@/$(date -u +%F)/" packaging/linux/$id.metainfo.xml.in \
    > "$tree/share/metainfo/$id.metainfo.xml"
chmod 644 "$tree/share/metainfo/$id.metainfo.xml"

echo "tar.gz"
name=db-manager-$version-linux-x64
cp -a "$tree" "$work/$name"
tar -C "$work" --owner=0 --group=0 --numeric-owner -czf "dist/$name.tar.gz" "$name"

echo "deb"
deb=$work/deb
mkdir -p "$deb/DEBIAN"
cp -a "$tree" "$deb/usr"
install -d "$deb/usr/share/doc/db-manager"
mv "$deb/usr/share/licenses/db-manager/LICENSE" "$deb/usr/share/doc/db-manager/copyright"
rm -r "$deb/usr/share/licenses"
glibc=$(objdump -T "$binary" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1 | cut -d_ -f2)
cat > "$deb/DEBIAN/control" <<CONTROL
Package: db-manager
Version: $package_version
Architecture: amd64
Section: database
Priority: optional
Maintainer: j-loewen <j-loewen@users.noreply.github.com>
Homepage: https://github.com/j-loewen/db-manager
Installed-Size: $(du -sk "$deb/usr" | cut -f1)
Depends: libc6 (>= $glibc), libgcc-s1, libfontconfig1, libssl3 | libssl3t64, libxkbcommon0, libxkbcommon-x11-0, libwayland-client0, libwayland-egl1, libegl1, libgl1, libx11-6, libx11-xcb1, libxcursor1, libxi6
Recommends: xdg-desktop-portal, gnome-keyring | org.freedesktop.secrets, ca-certificates
Suggests: libgssapi-krb5-2
Description: simple client for many types of databases
 $description
CONTROL
dpkg-deb --root-owner-group -Zxz --build "$deb" "dist/db-manager_${version}_amd64.deb" > /dev/null

echo "rpm"
cat > "$work/db-manager.spec" <<SPEC
Name: db-manager
Version: $package_version
Release: 1
Summary: Simple client for many types of databases
License: AGPL-3.0-only
URL: https://github.com/j-loewen/db-manager
# What the program links is found by rpmbuild; these it loads when it starts.
Requires: libxkbcommon.so.0()(64bit)
Requires: libxkbcommon-x11.so.0()(64bit)
Requires: libwayland-client.so.0()(64bit)
Requires: libwayland-egl.so.1()(64bit)
Requires: libEGL.so.1()(64bit)
Requires: libGL.so.1()(64bit)
Requires: libX11.so.6()(64bit)
Requires: libX11-xcb.so.1()(64bit)
Requires: libXcursor.so.1()(64bit)
Requires: libXi.so.6()(64bit)
Recommends: xdg-desktop-portal
Recommends: ca-certificates
%description
$description
%install
cp -a $tree %{buildroot}/usr
%files
/usr/bin/db-manager
/usr/share/applications/$id.desktop
/usr/share/icons/hicolor/scalable/apps/$id.svg
/usr/share/icons/hicolor/256x256/apps/$id.png
/usr/share/metainfo/$id.metainfo.xml
%license /usr/share/licenses/db-manager
SPEC
rpmbuild --quiet -bb --target x86_64 --define "_topdir $work/rpm" --define "_build_id_links none" \
    --define "debug_package %{nil}" --define "__strip /bin/true" "$work/db-manager.spec"
cp "$work"/rpm/RPMS/x86_64/*.rpm "dist/db-manager-$version-1.x86_64.rpm"

echo "AppImage"
app=$work/app
mkdir -p "$app"
cp -a "$tree" "$app/usr"
cp packaging/linux/$id.desktop "$app/"
cp packaging/linux/$id.png "$app/"
ln -s $id.png "$app/.DirIcon"
ln -s usr/bin/db-manager "$app/AppRun"
curl -fsSL --retry 3 -o "$work/runtime" "$runtime_url"
echo "$runtime_sha  $work/runtime" | sha256sum --check --quiet
mksquashfs "$app" "$work/squashfs" -root-owned -noappend -comp zstd -quiet -no-progress > /dev/null
cat "$work/runtime" "$work/squashfs" > "dist/$name.AppImage"
chmod 755 "dist/$name.AppImage"

ls -l dist
