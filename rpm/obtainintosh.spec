# The .rpm carries the files of the .deb. scripts/build-rpm.sh passes their
# directory as payload and the version as deb_version.
Name:           obtainintosh
Version:        %{deb_version}
Release:        1
Summary:        Track GitHub and Forgejo releases
# See the copyright file.
License:        MIT AND LicenseRef-Bundled-Crates AND LicenseRef-Bundled-Frontend AND (MIT OR Apache-2.0)
URL:            https://github.com/L-K-M/Obtainintosh
# Opens repositories in the browser.
Recommends:     xdg-utils

%description
Obtainintosh tracks programs and fonts published as GitHub and Forgejo
releases, checks them for new versions and downloads the package that fits
this system.

%install
mkdir -p %{buildroot}
cp -a %{payload}/. %{buildroot}/

%files
%{_bindir}/obtainintosh
# The GStreamer plugin that the Tauri bundler adds to every .deb.
%{_prefix}/lib/Obtainintosh
%{_datadir}/applications/Obtainintosh.desktop
%{_datadir}/icons/hicolor/*/apps/obtainintosh.png
%{_datadir}/metainfo/ch.lkmc.obtainintosh.metainfo.xml
%dir %{_datadir}/doc/obtainintosh
%license %{_datadir}/doc/obtainintosh/copyright
%license %{_datadir}/doc/obtainintosh/Third-Party-Notices.txt
%license %{_datadir}/doc/obtainintosh/Rust-Licenses.html
