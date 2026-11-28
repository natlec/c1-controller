FROM registry.fedoraproject.org/fedora:45

RUN dnf -y install --setopt=install_weak_deps=False \
        cargo rust clippy rustfmt gcc git-core \
        gtk4-devel libadwaita-devel libsoup3-devel \
        libglvnd-gles \
        openssl3-libs \
    && dnf clean all
