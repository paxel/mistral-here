# syntax=docker/dockerfile:1.7
# mistral_here Mistral Vibe layer: the agent, installed into the sandbox user's
# home from PyPI. It is the last layer of every chain, above the toolchains and
# the user and project layers, so a new Mistral Vibe release rebuilds this layer
# alone. VIBE_VERSION is an exact version resolved on the host (or a pin), and it
# is part of the layer hash.
#
# mistral-vibe is a Python package, so it goes into a venv under the sandbox
# user's home and its `vibe` binary is linked into ~/.local/bin. The version
# is resolved from PyPI's JSON API when "latest"/"stable" is passed, and the pin
# must exist: pip fails the build otherwise. A slow network gets three tries.
ARG BASE=mistral_here:base
FROM ${BASE}
ARG MH_USER=ni
ARG VIBE_VERSION=latest

USER ${MH_USER}
RUN set -eu \
 && version="${VIBE_VERSION}" \
 && case "${version}" in \
      latest|stable) version="$(curl -fsSL --proto =https --tlsv1.2 --max-time 15 --retry 3 https://pypi.org/pypi/mistral-vibe/json | jq -r '.info.version')" ;; \
    esac \
 && echo "${version}" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+' \
 && tries=0 \
 && while :; do \
      tries=$((tries + 1)); \
      if python3 -m venv "/home/${MH_USER}/.local/share/mistral-vibe" \
         && "/home/${MH_USER}/.local/share/mistral-vibe/bin/pip" install --no-cache-dir "mistral-vibe==${version}" \
         && ln -sf "/home/${MH_USER}/.local/share/mistral-vibe/bin/vibe" "/home/${MH_USER}/.local/bin/vibe"; then \
        break; \
      fi; \
      [ "${tries}" -lt 3 ] || exit 1; \
      echo "vibe: install failed, try ${tries} of 3" >&2; \
    done \
 && "/home/${MH_USER}/.local/bin/vibe" --version
# mistral_here manages Vibe's version itself (vibe_version), never the tool.
ENV VIBE_ENABLE_AUTO_UPDATE=false
USER root
