FROM registry.fedoraproject.org/fedora:45

RUN dnf -y install --setopt=install_weak_deps=False \
        cargo rust clippy rustfmt gcc make git-core \
        gtk4-devel libadwaita-devel libsoup3-devel libusb1-devel \
        libglvnd-gles \
        gstreamer1-devel gstreamer1-plugins-base-devel \
        gstreamer1-plugins-base gstreamer1-plugins-good \
        gstreamer1-plugin-gtk4 \
        pipewire-libs pipewire-gstreamer pipewire-utils \
        openssl3-libs \
        python3 python3-aiohttp python3-tomlkit \
        nodejs nodejs-npm \
    && dnf clean all
