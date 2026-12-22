# ADR 0012: Bearer tokens in a sidecar, placeholders in the session

Date: 2026-12-02
Status: accepted; amends ADR 0006 ("nothing is intercepted")

## Context

Every session holds the tokens it works with: Mistral's own login
(`MISTRAL_API_KEY` from the token file) and, with `--gh`, `GH_TOKEN`,
both from env-files. Anything that runs in the container can read them. A
prompt injection that gets a command run can send them anywhere the network
mode allows.

Docker Sandboxes solve this by keeping the key outside the sandbox: a proxy at
the boundary adds it to outgoing requests. Adding a header to an HTTPS request
means reading the request, which ADR 0006 ruled out ("intercepts nothing, TLS
stays end to end").

## Decision

`secrets = "proxy"` (`--secrets proxy`), default `env`, is a fourth restriction
axis. Like the others it is published by the root phase to
`/etc/mistral_here/secrets_mode` and stated in the system prompt.

* **Sidecar.** Per session, mistral_here starts a sidecar container that runs
  this binary (`mistral_here proxy`), mounted read-only into the session's image,
  with no capabilities, `no-new-privileges`, its own group (65532) and always the
  default runtime. Its configuration (real tokens, the CA key) is a 0600 file
  only it mounts.
* **Placeholders.** The session gets no env-file. Each token is replaced by a
  placeholder with the token's prefix (`mistral-test-…`, `gho_…`) and random hex.
* **Selective interception.** The session joins the sidecar's network
  namespace, and the root phase redirects every outgoing TCP connection except
  the proxy group's and loopback to the proxy. The proxy reads the original
  destination (`SO_ORIGINAL_DST`) and the TLS server name:
  * For a host that gets a key (`api.mistral.ai`; `api.github.com`,
    `github.com` and `uploads.github.com` for gh; Atlassian's API for twg's
    `TWG_TOKEN`), it terminates TLS with a leaf from a per-session CA. It
    replaces the placeholder in the request headers (inside Basic credentials
    too) and opens its own verified TLS connection to the original address.
  * Everything else, TLS to any other host and any other protocol, is passed
    to its original destination byte for byte. For those connections ADR
    0006's promise still holds.
* **CA.** The per-session CA certificate reaches the session through the ADR
  0009 path, with the company CA appended when `[tls] ca` is set. The CA key
  stays on the host and in the sidecar.
* **No fallback.** A sidecar that does not start stops the session. It never
  falls back to tokens in the container. Hosts that cannot run the binary in a
  Linux container (macOS) refuse `proxy`.

Not covered: AWS SigV4, kube client certificates, gcloud and azure tokens. They
keep their mounts (ADR 0005).

### Why a shared network namespace and not an `--internal` network

The decision in the interview named an `--internal` docker network, whose only
way out is the sidecar. Behind such a network the session's packets reach the
sidecar addressed to the sidecar, and the original destination of a non-HTTP
connection (`ssh` to port 22, say) is lost. Keeping it would mean routing
through the sidecar and a DNS forwarder of our own, and the allowlist's
resolver would have to move. In the sidecar's namespace the root phase's
redirect keeps the original destination, the allowlist (ADR 0006) and the
capture (ADR 0003) work unchanged, and the tokens are still only in the
sidecar's process and files. A connection that slips past the redirect carries
a placeholder, nothing more.

## Consequences

* Within this axis, the proxy reads the requests to the listed hosts in plain
  text. The capture still sees only ciphertext on the wire, plus the
  placeholder on loopback.
* The session cannot set its own hostname (docker refuses it in another
  container's namespace), and `--network` in `docker_args` is refused.
* The proxy speaks HTTP/1.1 to both sides of an opened connection; HTTP/2 is
  not offered there.
* Not verified on a real host: the redirect together with the allowlist,
  Mistral Vibe accepting a placeholder token, gh and git through the proxy, and
  Kata (mhere-1040) joining a runc sidecar's namespace.
