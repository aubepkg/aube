FROM fedora:45@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c
LABEL maintainer="jdx"

# Install packaging dependencies. `cargo vendor` is built in to the
# cargo shipped with Fedora, so we don't need a separate tool.
# `copr-cli` is installed from Fedora's own packages because
# Fedora 38+ enforces PEP 668 and blocks `pip install` into the
# system Python.
RUN dnf update -y && \
    dnf install -y \
        rpm-build \
        rpmdevtools \
        copr-cli \
        git \
        rust \
        cargo \
        gcc \
        openssl-devel \
        pkgconf-pkg-config \
        tar \
        gzip && \
    dnf clean all

RUN rpmdev-setuptree
