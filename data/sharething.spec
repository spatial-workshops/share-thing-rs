# Packages what scripts/build.sh made. Use scripts/build-rpm.sh, which passes `checkout` and `app_version`.
Name:           sharething
Version:        %{app_version}
Release:        1%{?dist}
Summary:        Share messages and files with people on the same local network
License:        LicenseRef-Not-Specified AND OFL-1.1
URL:            https://github.com/spatial-workshops/share-thing-rs

# Finds computers and .local names
Requires:       avahi
# Previews of PDF files
Requires:       poppler-utils
Requires:       hicolor-icon-theme
# Previews of videos
Recommends:     /usr/bin/ffmpeg

# The binary is already built.
%global debug_package %{nil}

%description
Send messages and files to people on the same local network. Computers connect to each other directly, with no
server or account. Works together with ShareThing for macOS.

%install
DESTDIR=%{buildroot} PREFIX=%{_prefix} %{checkout}/scripts/install.sh

%files
%{_bindir}/sharething
%{_datadir}/applications/com.spatial_workshops.ShareThing.desktop
%{_datadir}/icons/hicolor/*/apps/com.spatial_workshops.ShareThing*.svg
%{_datadir}/metainfo/com.spatial_workshops.ShareThing.metainfo.xml
