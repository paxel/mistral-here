# twg toolchain: Atlassian's Teamwork Graph CLI (Jira, Confluence, Bitbucket,
# JSM and the rest of the Atlassian work context). The binary is pinned and
# checked against the SHA256SUMS Atlassian publishes next to it.
#
# twg's agent skills are fetched at build time from the public twg-cli
# repository, pinned by commit and checksum; their licence (Atlassian Customer
# Agreement) does not allow mistral_here to ship them itself. The entrypoint
# hands them to Mistral. `twg-setup` is left out: installation and login belong
# to the image and the host, never to the agent.
ARG BASE=mistral_here:base
FROM ${BASE}
ARG MH_USER=ni
ARG TWG_VERSION=1.5.0
ARG TWG_SHA256_X64=e3e2c8df73cc8f94c6a30f640acc668e7e0a201e5ad75ce4b9150985fe1173be
ARG TWG_SHA256_ARM64=588060e5cbae56b658e9aeecea0cb53a99bdd6ededfb088d33691c494d049a1a
ARG TWG_SKILLS_COMMIT=1776e13ecabe7d9e35c9e44a0cfc073abd650256
ARG TWG_SKILLS_SHA256=e361fb368ae683c486349faa64d25f1c4ce7b5fa4b6f2e287fbd164ca00f74c4

# Runtime telemetry off in every session with this toolchain.
ENV DO_NOT_TRACK=1

RUN arch="$(dpkg --print-architecture)"; \
    case "$arch" in amd64) a=x64; sum="${TWG_SHA256_X64}" ;; arm64) a=arm64; sum="${TWG_SHA256_ARM64}" ;; *) echo "unsupported arch $arch"; exit 1 ;; esac; \
    curl -fsSL --proto =https --tlsv1.2 --retry 5 --retry-delay 3 --retry-all-errors --connect-timeout 20 -o /tmp/twg \
      "https://teamwork-graph.atlassian.com/cli/twg-linux-${a}-v${TWG_VERSION}" \
 && echo "${sum}  /tmp/twg" | sha256sum -c - \
 && install -m 755 /tmp/twg /usr/local/bin/twg && rm /tmp/twg \
 && curl -fsSL --proto =https --tlsv1.2 --retry 5 --retry-delay 3 --retry-all-errors --connect-timeout 20 -o /tmp/twg-cli.tar.gz \
      "https://codeload.github.com/atlassian/twg-cli/tar.gz/${TWG_SKILLS_COMMIT}" \
 && echo "${TWG_SKILLS_SHA256}  /tmp/twg-cli.tar.gz" | sha256sum -c - \
 && mkdir -p /usr/local/share/mistral_here/twg-skills \
 && tar -xzf /tmp/twg-cli.tar.gz -C /usr/local/share/mistral_here/twg-skills --strip-components=2 \
      "twg-cli-${TWG_SKILLS_COMMIT}/skills" \
 && rm -rf /tmp/twg-cli.tar.gz \
      /usr/local/share/mistral_here/twg-skills/README.md \
      /usr/local/share/mistral_here/twg-skills/twg-setup \
      /usr/local/share/mistral_here/twg-skills/*/agents \
 && printf '%s\n' "${TWG_SKILLS_COMMIT}" > /usr/local/share/mistral_here/twg-skills/.version \
 && chmod -R a+rX /usr/local/share/mistral_here/twg-skills \
 && ln -s /usr/local/lib/mistral_here/cloud-shim.sh /usr/local/lib/mistral_here/shims/twg \
 && install -d -o "${MH_USER}" -g "$(id -g "${MH_USER}")" \
      "/home/${MH_USER}/.config" \
      "/home/${MH_USER}/.config/twg" \
 && test -f /usr/local/share/mistral_here/twg-skills/twg/SKILL.md \
 && twg --version
