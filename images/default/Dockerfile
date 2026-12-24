FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

ARG DEBIAN_FRONTEND=noninteractive
SHELL ["/bin/bash", "-o", "pipefail", "-c"]

RUN apt-get update \
  && apt-get install -y --no-install-recommends \
    bash ca-certificates curl wget git jq unzip zip xz-utils procps sudo locales less file \
    openssh-client iproute2 \
    python3 python3-pip python3-venv python3-pil python3-pyatspi gir1.2-atspi-2.0 \
    chromium fonts-dejavu fonts-liberation fonts-noto-cjk \
    xvfb xfce4-session xfwm4 xfdesktop4 xfce4-panel xfce4-terminal xfce4-settings \
    dbus-x11 at-spi2-core libglib2.0-bin gsettings-desktop-schemas x11-utils x11vnc websockify scrot xdotool libnss3-tools \
  && novnc=$(mktemp -d) && chown _apt "$novnc" \
  && (cd "$novnc" && apt-get download novnc) \
  && dpkg-deb -x "$novnc"/novnc_*.deb "$novnc/root" \
  && cp -a "$novnc/root/usr/share/novnc" /usr/share/ \
  && cp -a "$novnc/root/usr/share/doc/novnc" /usr/share/doc/ \
  && rm -rf "$novnc" /var/lib/apt/lists/* \
  && test -f /usr/share/novnc/vnc.html \
  && sed -i 's/^# *\(en_US.UTF-8\)/\1/' /etc/locale.gen \
  && locale-gen

ARG NODE_VERSION=26.14.0
RUN case "$(dpkg --print-architecture)" in \
    amd64) node_arch=x64 node_sha256=9d71dc178e15eb59247e7acfc863b1ad501d0c8feffbec81ff775d43cfb0e8f1 ;; \
    arm64) node_arch=arm64 node_sha256=99064162db575e6a4cf77a6c34ea278b41d535808078766ec6ebd833915e872b ;; \
    *) echo "no Node.js build for $(dpkg --print-architecture)" >&2; exit 1 ;; \
  esac \
  && archive=/tmp/node-v$NODE_VERSION-linux-$node_arch.tar.xz \
  && curl -fsSL "https://nodejs.org/dist/v$NODE_VERSION/node-v$NODE_VERSION-linux-$node_arch.tar.xz" -o "$archive" \
  && printf '%s  %s\n' "$node_sha256" "$archive" | sha256sum -c - \
  && tar -xJf "$archive" -C /usr/local --strip-components=1 --no-same-owner \
  && rm -rf "$archive" /usr/local/CHANGELOG.md /usr/local/README.md /usr/local/include/node /usr/local/share/man \
  && mv /usr/local/LICENSE /usr/local/share/doc/node/LICENSE \
  && rm -rf /usr/share/man/* /usr/share/info/* /var/cache/apt/archives/* /var/cache/debconf/*-old \
  && find /usr/share/locale -mindepth 1 -maxdepth 1 ! -name 'en*' ! -name 'C*' ! -name 'locale.alias' -exec rm -rf {} + \
  && if dpkg -s nodejs > /dev/null 2>&1; then echo "Debian's nodejs is installed" >&2; exit 1; fi \
  && node_reported=$(node --version) \
  && if [[ "$node_reported" != "v$NODE_VERSION" ]]; then echo "node --version is $node_reported, not v$NODE_VERSION" >&2; exit 1; fi \
  && npm --version \
  && npx --version

RUN useradd --uid 1000 --create-home --shell /bin/bash kumoba \
  && printf '%s\n' 'kumoba ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/kumoba \
  && printf '%s\n' 'Defaults env_keep += "HTTP_PROXY HTTPS_PROXY NO_PROXY http_proxy https_proxy no_proxy"' > /etc/sudoers.d/proxy \
  && chmod 0440 /etc/sudoers.d/kumoba /etc/sudoers.d/proxy \
  && mkdir -p /workspace \
  && chown kumoba:kumoba /workspace

COPY kumoba-guest kumoba-view /usr/local/bin/
COPY rootfs/ /
RUN chmod 0755 /usr/local/bin/kumoba-guest /usr/local/bin/kumoba-view /usr/local/bin/kumoba-desktop /usr/local/bin/kumoba-browse

ENV LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8
WORKDIR /workspace
