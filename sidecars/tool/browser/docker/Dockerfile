# Baybo browser-sidecar image: consumer Google Chrome inside an Xvfb display
# so the agent gets a non-headless Chrome (better simulates a real user,
# dodges `HeadlessChrome` fingerprint checks). The TS sidecar stays on
# the host and connects via CDP — `args.browserUrl =
# http://127.0.0.1:<published>`.
#
# **Why consumer Chrome (not Chrome for Testing)**: same Blink/V8/Skia
# source, same proprietary codecs and Widevine, but several anti-bot
# vendors (Cloudflare/Akamai/DataDome/etc.) maintain separate fingerprints
# for the "for Testing" build — different installer signature, no Google
# sign-in code paths, slightly different startup behavior. Consumer Chrome
# matches what real users have installed and so is harder to flag as
# automated infrastructure.
#
FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

# Container infrastructure only — Xvfb display + VNC stack + CDP relay
# (socat) + tini + fonts. Chrome's runtime libraries (libnss3, libgbm1,
# libgtk-3-0, etc.) are pulled in transitively by the
# `google-chrome-stable` apt install below; no need to list them here.
# `fonts-noto-cjk` and `fonts-noto-color-emoji` cover the long tail of
# non-Latin scripts the agent might encounter; `fluxbox` is a tiny WM so
# windowed pages don't render against a blank root.
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates \
      tini \
      wget \
      xvfb \
      x11vnc \
      fluxbox \
      novnc \
      websockify \
      socat \
      x11-utils \
      fonts-noto-core \
      fonts-noto-cjk \
      fonts-noto-color-emoji \
 && rm -rf /var/lib/apt/lists/*

# Both arguments come from Google's stable amd64 package index. Scope them
# to this layer so updates reuse Xvfb, fonts and the rest of the base.
ARG CHROME_VERSION
ARG CHROME_SHA256
RUN wget -q -O /tmp/chrome.deb \
      "https://dl.google.com/linux/chrome/deb/pool/main/g/google-chrome-stable/google-chrome-stable_${CHROME_VERSION}_amd64.deb" \
 && echo "${CHROME_SHA256}  /tmp/chrome.deb" | sha256sum -c - \
 && test "$(dpkg-deb -f /tmp/chrome.deb Version)" = "${CHROME_VERSION}" \
 && apt-get update \
 && apt-get install -y --no-install-recommends /tmp/chrome.deb \
 && rm /tmp/chrome.deb \
 && rm -rf /var/lib/apt/lists/* \
 && ln -sf /usr/bin/google-chrome /usr/local/bin/chrome

# COPY + chmod is what makes the entrypoint executable/readable. The
# host-side file's mode bit is lost via `decompress_to`'s umask handling
# (crates/gateway/src/sidecar/assets.rs), so set the full mode explicitly.
COPY entrypoint.sh /usr/local/bin/baybo-browser-entrypoint.sh
RUN chmod 755 /usr/local/bin/baybo-browser-entrypoint.sh

# Operator UID is overridden at `docker run` time via `--user $(id -u):$(id -g)`
# so files written into `/data/profile` are owned by the host operator
# (lets the same profile dir round-trip between host-headless and docker
# modes cleanly). The `baybo` user just guarantees a writeable HOME for
# the rare case the operator skips `--user`.
RUN groupadd --system --gid 1000 baybo \
 && useradd --system --gid baybo --uid 1000 --create-home --home-dir /home/baybo baybo \
 && mkdir -p /data/profile /data/fonts \
 && chown -R baybo:baybo /data /home/baybo
USER baybo
WORKDIR /home/baybo

# 9223 is the socat relay (entrypoint.sh) — Chrome 134+ silently ignores
# `--remote-debugging-address=0.0.0.0` so we bind Chrome to loopback 9222
# and relay 0.0.0.0:9223 → 127.0.0.1:9222. Only 9223 should ever be
# port-mapped.
EXPOSE 9223

ENTRYPOINT ["/usr/bin/tini", "-g", "--", "/usr/local/bin/baybo-browser-entrypoint.sh"]
