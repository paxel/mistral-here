//! The shipped toolchains. Each one is an image layer with a fixed build
//! order, the host caches it wants mounted, the egress domains it needs and the
//! language servers it provides. Enabling a toolchain is meant to be enough:
//! no further configuration, no user-written Dockerfile.

use anyhow::{Result, bail};

/// A host cache directory mounted into the container for a toolchain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cache {
    /// Key of the `[caches]` config override, also the name under
    /// `~/.config/mistral_here/cache/` when `caches.isolated` is set.
    pub key: &'static str,
    /// Default host path, `~` expanded later.
    pub host: &'static str,
    /// Container target. Relative paths are resolved against the container
    /// home, absolute ones are used as they are.
    pub container: &'static str,
    /// Mount these subdirectories instead of the directory itself. Used where
    /// the parent holds image-owned content that must not be shadowed
    /// (`~/.cargo/bin`, the baked Android command line tools).
    pub subdirs: &'static [&'static str],
}

/// A language server declaration: the binary the toolchain image puts on PATH.
/// Vibe picks language servers up itself; the entry records what the
/// toolchain ships.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lsp {
    pub name: &'static str,
    pub command: &'static str,
    pub args: &'static [&'static str],
    /// `(extension, language id)` pairs.
    pub extensions: &'static [(&'static str, &'static str)],
}

/// What a toolchain needs from `docker run` beyond its image layer (ADR 0010).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunNeeds {
    /// Drop `--security-opt no-new-privileges`, because setuid helpers in the
    /// image must work. The layer is expected to leave no other setuid file.
    pub allow_new_privileges: bool,
    /// Run with `--security-opt apparmor=unconfined`: Docker's default
    /// AppArmor profile denies every `mount`, which no capability can lift.
    /// Ignored by the daemon on hosts without AppArmor.
    pub apparmor_unconfined: bool,
    /// Run with `--security-opt systempaths=unconfined`: without Docker's
    /// masks and read-only binds over `/proc`, the sandbox's procfs is "fully
    /// visible" and a nested container may mount a procfs of its own.
    pub system_paths_unconfined: bool,
    /// Syscalls allowed on top of Docker's default seccomp profile.
    pub syscalls: &'static [&'static str],
    /// Host device nodes passed through (`--device`).
    pub devices: &'static [&'static str],
    /// Named docker volumes, `(key, container path relative to the container
    /// home)`. The volume is `mistral_here-<key>-<sha8(project path)>`, one per
    /// project, for content that cannot live on a bind mount.
    pub volumes: &'static [(&'static str, &'static str)],
}

impl RunNeeds {
    pub const NONE: RunNeeds = RunNeeds {
        allow_new_privileges: false,
        apparmor_unconfined: false,
        system_paths_unconfined: false,
        syscalls: &[],
        devices: &[],
        volumes: &[],
    };
}

/// What rootless podman needs that Docker's default profile reserves for
/// `CAP_SYS_ADMIN` (namespaces, mounts, the session keyring) or
/// `CAP_SYS_CHROOT` (`chroot`: layers are unpacked inside a chroot of the
/// layer directory). Generated into the profile by `seccomp::profile`; `bpf`
/// is deliberately absent.
pub const PODMAN_SYSCALLS: &[&str] = &[
    "unshare",
    "clone",
    "clone3",
    "setns",
    "mount",
    "umount2",
    "pivot_root",
    "mount_setattr",
    "open_tree",
    "move_mount",
    "fsopen",
    "fsconfig",
    "fsmount",
    "fspick",
    "sethostname",
    "setdomainname",
    "keyctl",
    "chroot",
];

/// The toolchain that runs containers inside the sandbox; the entrypoint and
/// the session environment key on it.
pub const CONTAINERS: &str = "docker";

/// One shipped toolchain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Toolchain {
    pub name: &'static str,
    /// Extra names accepted on the command line (`--c` for `cpp`).
    pub aliases: &'static [&'static str],
    pub description: &'static str,
    /// Build position in the chain. Lower builds first, closer to the base.
    ///
    /// A docker layer's cache key includes everything beneath it, so a layer at
    /// the bottom is rebuilt only when the base or its own definition changes,
    /// while one at the top is rebuilt whenever anything below it is inserted.
    /// The expensive toolchains therefore go first: `dart` (a ~2.5GB Flutter
    /// checkout) at 10, the single-binary cloud tools last. Adding `--terraform`
    /// to an existing chain then costs one small layer instead of re-downloading
    /// Flutter.
    ///
    /// Dependencies outrank cost: an implied toolchain must build before the one
    /// that implies it, which is why `node` and `uv` sit below `python` although
    /// they are cheaper, and `android` sits above `jvm`.
    pub order: u32,
    /// Toolchains pulled in automatically.
    pub implies: &'static [&'static str],
    pub dockerfile: &'static str,
    /// Further files of the build context, `(name in the context, content)`,
    /// such as lockfiles; they are part of the layer hash.
    pub files: &'static [(&'static str, &'static str)],
    pub caches: &'static [Cache],
    /// Hosts this toolchain needs when the egress allowlist is on.
    pub domains: &'static [&'static str],
    pub lsp: &'static [Lsp],
    /// Host credential directories mounted when the cloud mode is not `none`.
    /// `(host path, container path relative to the container home)`.
    pub credentials: &'static [(&'static str, &'static str)],
    /// Run-shape changes this toolchain needs; `RunNeeds::NONE` for all but
    /// `docker`.
    pub run: RunNeeds,
}

const NODE: &str = include_str!("../images/toolchains/node.dockerfile");
const UV: &str = include_str!("../images/toolchains/uv.dockerfile");
const PYTHON: &str = include_str!("../images/toolchains/python.dockerfile");
const JVM: &str = include_str!("../images/toolchains/jvm.dockerfile");
const ANDROID: &str = include_str!("../images/toolchains/android.dockerfile");
const RUST: &str = include_str!("../images/toolchains/rust.dockerfile");
const GO: &str = include_str!("../images/toolchains/go.dockerfile");
const CPP: &str = include_str!("../images/toolchains/cpp.dockerfile");
const DART: &str = include_str!("../images/toolchains/dart.dockerfile");
const DOCS: &str = include_str!("../images/toolchains/docs.dockerfile");
const K8S: &str = include_str!("../images/toolchains/k8s.dockerfile");
const TERRAFORM: &str = include_str!("../images/toolchains/terraform.dockerfile");
const AWS: &str = include_str!("../images/toolchains/aws.dockerfile");
const GCLOUD: &str = include_str!("../images/toolchains/gcloud.dockerfile");
const AZURE: &str = include_str!("../images/toolchains/azure.dockerfile");
const DOCKER: &str = include_str!("../images/toolchains/docker.dockerfile");
const TWG: &str = include_str!("../images/toolchains/twg.dockerfile");

/// Hosts every session needs, independent of the enabled toolchains.
pub const BASE_DOMAINS: &[&str] = &[
    "api.mistral.ai",
    "chat.mistral.ai",
    "auth.mistral.ai",
    "console.mistral.ai",
    "mistral.ai",
];

/// The shipped registry.
pub const TOOLCHAINS: &[Toolchain] = &[
    Toolchain {
        name: "node",
        aliases: &["npm", "js"],
        description: "Node.js, npm, pnpm, yarn, TypeScript",
        order: 80,
        implies: &[],
        dockerfile: NODE,
        files: &[
            (
                "package.json",
                include_str!("../images/toolchains/node/package.json"),
            ),
            (
                "package-lock.json",
                include_str!("../images/toolchains/node/package-lock.json"),
            ),
        ],
        caches: &[Cache {
            key: "npm",
            host: "~/.npm",
            container: ".npm",
            subdirs: &[],
        }],
        domains: &["deb.nodesource.com", "registry.npmjs.org", "nodejs.org"],
        lsp: &[Lsp {
            name: "typescript-language-server",
            command: "typescript-language-server",
            args: &["--stdio"],
            extensions: &[
                (".ts", "typescript"),
                (".tsx", "typescriptreact"),
                (".js", "javascript"),
                (".jsx", "javascriptreact"),
                (".mts", "typescript"),
                (".cts", "typescript"),
            ],
        }],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "uv",
        aliases: &[],
        description: "uv/uvx, also how most MCP servers are launched",
        order: 90,
        implies: &[],
        dockerfile: UV,
        files: &[],
        caches: &[Cache {
            key: "uv",
            host: "~/.cache/uv",
            container: ".cache/uv",
            subdirs: &[],
        }],
        domains: &[
            "astral.sh",
            "pypi.org",
            "files.pythonhosted.org",
            "github.com",
        ],
        lsp: &[],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "python",
        aliases: &[],
        description: "poetry, ruff, mypy, uv, pyright",
        order: 100,
        implies: &["node", "uv"],
        dockerfile: PYTHON,
        files: &[
            (
                "requirements.txt",
                include_str!("../images/toolchains/python/requirements.txt"),
            ),
            (
                "pyright-package.json",
                include_str!("../images/toolchains/python/package.json"),
            ),
            (
                "pyright-package-lock.json",
                include_str!("../images/toolchains/python/package-lock.json"),
            ),
        ],
        caches: &[Cache {
            key: "pip",
            host: "~/.cache/pip",
            container: ".cache/pip",
            subdirs: &[],
        }],
        domains: &["pypi.org", "files.pythonhosted.org"],
        lsp: &[Lsp {
            name: "pyright",
            command: "pyright-langserver",
            args: &["--stdio"],
            extensions: &[(".py", "python"), (".pyi", "python")],
        }],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "jvm",
        aliases: &[],
        description: "GraalVM CE 21, Maven, Gradle, kotlinc, jdtls",
        order: 30,
        implies: &[],
        dockerfile: JVM,
        files: &[],
        caches: &[
            Cache {
                key: "m2",
                host: "~/.m2",
                container: ".m2",
                subdirs: &[],
            },
            Cache {
                key: "gradle",
                host: "~/.gradle",
                container: ".gradle",
                subdirs: &[],
            },
        ],
        domains: &[
            "repo.maven.apache.org",
            "repo1.maven.org",
            "plugins.gradle.org",
            "services.gradle.org",
            "download.eclipse.org",
            "github.com",
        ],
        lsp: &[Lsp {
            name: "jdtls",
            command: "jdtls",
            args: &[],
            extensions: &[(".java", "java")],
        }],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "android",
        aliases: &[],
        description: "Android command line tools and platform-tools (no emulator)",
        order: 35,
        implies: &["jvm"],
        dockerfile: ANDROID,
        files: &[],
        caches: &[Cache {
            key: "android",
            host: "~/Android/Sdk",
            container: "/opt/android-sdk",
            subdirs: &["platforms", "build-tools", "ndk"],
        }],
        domains: &["dl.google.com", "maven.google.com", "services.gradle.org"],
        lsp: &[],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "rust",
        aliases: &[],
        description: "rustup stable, clippy, rustfmt, rust-analyzer",
        order: 40,
        implies: &[],
        dockerfile: RUST,
        files: &[],
        caches: &[Cache {
            key: "cargo",
            host: "~/.cargo",
            container: ".cargo",
            subdirs: &["registry", "git"],
        }],
        domains: &[
            "static.rust-lang.org",
            "sh.rustup.rs",
            "crates.io",
            "index.crates.io",
            "static.crates.io",
        ],
        lsp: &[Lsp {
            name: "rust-analyzer",
            command: "rust-analyzer",
            args: &[],
            extensions: &[(".rs", "rust")],
        }],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "go",
        aliases: &[],
        description: "Go toolchain and gopls",
        order: 60,
        implies: &[],
        dockerfile: GO,
        files: &[],
        caches: &[Cache {
            key: "go",
            host: "~/go/pkg/mod",
            container: "go/pkg/mod",
            subdirs: &[],
        }],
        domains: &[
            "go.dev",
            "proxy.golang.org",
            "sum.golang.org",
            "storage.googleapis.com",
        ],
        lsp: &[Lsp {
            name: "gopls",
            command: "gopls",
            args: &[],
            extensions: &[(".go", "go")],
        }],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "cpp",
        aliases: &["c"],
        description: "cmake, ninja, gdb, clang, clangd, valgrind, conan",
        order: 70,
        implies: &[],
        dockerfile: CPP,
        files: &[(
            "requirements.txt",
            include_str!("../images/toolchains/cpp/requirements.txt"),
        )],
        caches: &[Cache {
            key: "conan",
            host: "~/.conan2",
            container: ".conan2",
            subdirs: &[],
        }],
        domains: &["center.conan.io", "pypi.org", "files.pythonhosted.org"],
        lsp: &[Lsp {
            name: "clangd",
            command: "clangd",
            args: &[],
            extensions: &[
                (".c", "c"),
                (".h", "c"),
                (".cc", "cpp"),
                (".cpp", "cpp"),
                (".cxx", "cpp"),
                (".hpp", "cpp"),
                (".hxx", "cpp"),
            ],
        }],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "dart",
        aliases: &["flutter"],
        description: "Flutter and Dart SDK with the Dart language server",
        order: 10,
        implies: &[],
        dockerfile: DART,
        files: &[],
        caches: &[Cache {
            key: "pub",
            host: "~/.pub-cache",
            container: ".pub-cache",
            subdirs: &[],
        }],
        domains: &[
            "pub.dev",
            "storage.googleapis.com",
            "github.com",
            "dl.google.com",
        ],
        lsp: &[Lsp {
            name: "dart",
            command: "dart",
            args: &["language-server", "--protocol=lsp"],
            extensions: &[(".dart", "dart")],
        }],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "docs",
        aliases: &[],
        description: "plantuml, d2, typst, pandoc (graphviz is in the base)",
        order: 110,
        implies: &[],
        dockerfile: DOCS,
        files: &[],
        caches: &[],
        domains: &["github.com", "objects.githubusercontent.com"],
        lsp: &[],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "k8s",
        aliases: &["kubernetes"],
        description: "kubectl, helm, kustomize",
        order: 130,
        implies: &[],
        dockerfile: K8S,
        files: &[],
        caches: &[],
        domains: &[
            "dl.k8s.io",
            "get.helm.sh",
            "github.com",
            "storage.googleapis.com",
        ],
        lsp: &[],
        credentials: &[("~/.kube", ".kube")],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "terraform",
        aliases: &[],
        description: "terraform",
        order: 140,
        implies: &[],
        dockerfile: TERRAFORM,
        files: &[],
        caches: &[],
        domains: &["releases.hashicorp.com", "registry.terraform.io"],
        lsp: &[],
        credentials: &[],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "aws",
        aliases: &[],
        description: "AWS CLI v2",
        order: 120,
        implies: &[],
        dockerfile: AWS,
        files: &[],
        caches: &[],
        domains: &["awscli.amazonaws.com"],
        lsp: &[],
        credentials: &[("~/.aws", ".aws")],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "gcloud",
        aliases: &[],
        description: "Google Cloud CLI (large)",
        order: 20,
        implies: &[],
        dockerfile: GCLOUD,
        files: &[],
        caches: &[],
        domains: &["dl.google.com", "googleapis.com"],
        lsp: &[],
        credentials: &[("~/.config/gcloud", ".config/gcloud")],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "azure",
        aliases: &["az"],
        description: "Azure CLI",
        order: 50,
        implies: &[],
        dockerfile: AZURE,
        files: &[(
            "requirements.txt",
            include_str!("../images/toolchains/azure/requirements.txt"),
        )],
        caches: &[],
        domains: &["pypi.org", "files.pythonhosted.org"],
        lsp: &[],
        credentials: &[("~/.azure", ".azure")],
        run: RunNeeds::NONE,
    },
    Toolchain {
        name: "docker",
        aliases: &["podman"],
        description: "rootless podman, docker CLI shim and API socket: nested containers, testcontainers",
        order: 150,
        implies: &[],
        dockerfile: DOCKER,
        files: &[],
        caches: &[],
        // Subdomains are included by the allowlist, so `docker.io` covers
        // registry-1, auth and index; the Hub's blobs come from Cloudflare.
        domains: &[
            "docker.io",
            "production.cloudflare.docker.com",
            "ghcr.io",
            "pkg-containers.githubusercontent.com",
            "quay.io",
        ],
        lsp: &[],
        credentials: &[],
        run: RunNeeds {
            allow_new_privileges: true,
            apparmor_unconfined: true,
            system_paths_unconfined: true,
            syscalls: PODMAN_SYSCALLS,
            // pasta, the rootless network, builds the container's interface
            // on a tap device; the sandbox has no /dev/net/tun of its own.
            devices: &["/dev/net/tun"],
            volumes: &[("containers", ".local/share/containers/storage")],
        },
    },
    Toolchain {
        name: "twg",
        aliases: &["atlassian"],
        description: "Atlassian Teamwork Graph CLI: Jira, Confluence, Bitbucket, JSM",
        order: 160,
        implies: &[],
        dockerfile: TWG,
        files: &[],
        caches: &[],
        // The user's own `<site>.atlassian.net` goes in through `net_allow`.
        domains: &[
            "api.atlassian.com",
            "id.atlassian.com",
            "teamwork-graph.atlassian.com",
            "api.bitbucket.org",
        ],
        lsp: &[],
        credentials: &[("~/.config/twg", ".config/twg")],
        run: RunNeeds::NONE,
    },
];

/// Look a toolchain up by its name or one of its aliases.
pub fn find(name: &str) -> Option<&'static Toolchain> {
    TOOLCHAINS
        .iter()
        .find(|t| t.name == name || t.aliases.contains(&name))
}

/// Canonical name for a name or alias.
pub fn canonical(name: &str) -> Option<&'static str> {
    find(name).map(|t| t.name)
}

/// Expand implications, drop duplicates, sort into build order.
///
/// The result is independent of the order the names were given, so a
/// combination always produces one tag and one hash.
pub fn resolve(names: &[String]) -> Result<Vec<&'static Toolchain>> {
    let mut out: Vec<&'static Toolchain> = Vec::new();
    let mut queue: Vec<String> = names.to_vec();
    while let Some(name) = queue.pop() {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let Some(t) = find(name) else {
            bail!(
                "unknown toolchain '{name}'; known: {}",
                TOOLCHAINS
                    .iter()
                    .map(|t| t.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        };
        if out.iter().any(|o| o.name == t.name) {
            continue;
        }
        out.push(t);
        queue.extend(t.implies.iter().map(|s| (*s).to_string()));
    }
    out.sort_by(|a, b| a.order.cmp(&b.order).then(a.name.cmp(b.name)));
    Ok(out)
}

/// Names in build order, for tags, session info and messages.
pub fn names(chain: &[&Toolchain]) -> Vec<String> {
    chain.iter().map(|t| t.name.to_string()).collect()
}

/// Every domain the chain needs, plus the ones every session needs.
pub fn domains(chain: &[&Toolchain]) -> Vec<String> {
    let mut v: Vec<String> = BASE_DOMAINS.iter().map(|d| (*d).to_string()).collect();
    for t in chain {
        for d in t.domains {
            if !v.iter().any(|x| x == d) {
                v.push((*d).to_string());
            }
        }
    }
    v
}

/// The union of what a chain needs from `docker run` (see `RunNeeds`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChainRun {
    pub allow_new_privileges: bool,
    pub apparmor_unconfined: bool,
    pub system_paths_unconfined: bool,
    pub syscalls: Vec<&'static str>,
    pub devices: Vec<&'static str>,
    pub volumes: Vec<(&'static str, &'static str)>,
}

/// The union of what the chain needs from `docker run`.
pub fn run_needs(chain: &[&Toolchain]) -> ChainRun {
    let mut run = ChainRun::default();
    for t in chain {
        run.allow_new_privileges |= t.run.allow_new_privileges;
        run.apparmor_unconfined |= t.run.apparmor_unconfined;
        run.system_paths_unconfined |= t.run.system_paths_unconfined;
        for s in t.run.syscalls {
            if !run.syscalls.contains(s) {
                run.syscalls.push(s);
            }
        }
        for d in t.run.devices {
            if !run.devices.contains(d) {
                run.devices.push(d);
            }
        }
        run.volumes.extend(t.run.volumes.iter().copied());
    }
    run
}

/// Credential directories the chain wants when the cloud mode allows them.
pub fn credentials(chain: &[&Toolchain]) -> Vec<(&'static str, &'static str)> {
    chain
        .iter()
        .flat_map(|t| t.credentials.iter().copied())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(names: &[&str]) -> Vec<&'static str> {
        let v: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
        resolve(&v)
            .unwrap_or_default()
            .iter()
            .map(|t| t.name)
            .collect()
    }

    #[test]
    fn order_is_independent_of_input_order() {
        assert_eq!(resolved(&["rust", "jvm"]), resolved(&["jvm", "rust"]));
        assert_eq!(resolved(&["rust", "jvm"]), vec!["jvm", "rust"]);
    }

    /// The expensive toolchains must sit at the bottom of the chain, or adding a
    /// cheap one on top rebuilds them (a docker layer's cache key includes
    /// everything beneath it).
    #[test]
    fn expensive_toolchains_build_before_cheap_ones() {
        let position = |name: &str| find(name).map_or(u32::MAX, |t| t.order);
        for cheap in ["terraform", "k8s", "aws", "docs", "docker", "twg"] {
            for expensive in ["dart", "gcloud", "jvm", "rust"] {
                assert!(
                    position(expensive) < position(cheap),
                    "{expensive} must build before {cheap}"
                );
            }
        }
        // Dart is the most expensive thing shipped, so nothing goes below it.
        let dart = position("dart");
        for t in TOOLCHAINS {
            assert!(
                t.name == "dart" || t.order > dart,
                "{} is below dart",
                t.name
            );
        }
    }

    #[test]
    fn implications_are_pulled_in_before_their_dependant() {
        assert_eq!(resolved(&["android"]), vec!["jvm", "android"]);
        assert_eq!(resolved(&["python"]), vec!["node", "uv", "python"]);
    }

    #[test]
    fn duplicates_and_aliases_collapse() {
        assert_eq!(resolved(&["node", "npm", "js"]), vec!["node"]);
        assert_eq!(resolved(&["c"]), vec!["cpp"]);
        assert_eq!(canonical("flutter"), Some("dart"));
        assert_eq!(canonical("nope"), None);
    }

    #[test]
    fn unknown_name_is_an_error() {
        assert!(resolve(&["zig".to_string()]).is_err());
    }

    #[test]
    fn registry_is_consistent() {
        for t in TOOLCHAINS {
            assert!(!t.dockerfile.is_empty(), "{}", t.name);
            assert!(
                t.dockerfile.contains("FROM ${BASE}"),
                "{} must build on BASE",
                t.name
            );
            for i in t.implies {
                let Some(implied) = find(i) else {
                    panic!("{} implies unknown toolchain {i}", t.name)
                };
                assert!(
                    implied.order < t.order,
                    "{} must build after {}",
                    t.name,
                    implied.name
                );
            }
            assert!(
                TOOLCHAINS.iter().filter(|o| o.order == t.order).count() == 1,
                "duplicate order {}",
                t.order
            );
        }
    }

    /// `pyright-langserver` only speaks LSP and exits 1 on `--version`, which
    /// failed the python layer's build; the smoke check asks `pyright` instead.
    #[test]
    fn python_layer_smoke_checks_pyright_without_starting_the_server() {
        assert!(!PYTHON.contains("pyright-langserver --version"));
        assert!(PYTHON.contains("pyright --version"));
        assert!(PYTHON.contains("command -v pyright-langserver"));
    }

    #[test]
    fn only_cloud_toolchains_carry_credentials() {
        for t in TOOLCHAINS {
            let expected = matches!(t.name, "k8s" | "aws" | "gcloud" | "azure" | "twg");
            assert_eq!(
                !t.credentials.is_empty(),
                expected,
                "{} credentials",
                t.name
            );
        }
        // In chain order: aws builds before k8s.
        let chain = resolve(&["k8s".to_string(), "aws".to_string()]).unwrap_or_default();
        assert_eq!(
            credentials(&chain),
            vec![("~/.aws", ".aws"), ("~/.kube", ".kube")]
        );
    }

    #[test]
    fn only_docker_changes_the_run_shape() {
        for t in TOOLCHAINS {
            assert_eq!(t.run != RunNeeds::NONE, t.name == CONTAINERS, "{}", t.name);
        }
        let chain = resolve(&["rust".to_string()]).unwrap_or_default();
        assert_eq!(run_needs(&chain), ChainRun::default());
        let chain = resolve(&["docker".to_string(), "rust".to_string()]).unwrap_or_default();
        let run = run_needs(&chain);
        assert!(run.allow_new_privileges);
        assert!(run.apparmor_unconfined);
        assert!(run.system_paths_unconfined);
        assert_eq!(run.syscalls, PODMAN_SYSCALLS);
        assert_eq!(run.devices, vec!["/dev/net/tun"]);
        assert_eq!(
            run.volumes,
            vec![("containers", ".local/share/containers/storage")]
        );
    }

    /// With `no-new-privileges` off, the layer must leave no setuid or setgid
    /// file at all and fail its build otherwise; the uid-mapping helpers get
    /// file capabilities, which is the only form the kernel accepts from a
    /// process without CAP_SYS_ADMIN (ADR 0010).
    #[test]
    fn docker_layer_strips_every_setuid_file_and_caps_the_helpers() {
        let d = find("docker").map_or("", |t| t.dockerfile);
        assert!(d.contains(r"\( -perm -4000 -o -perm -2000 \) -exec chmod ug-s {} +"));
        assert!(d.contains(r#"[ -z "${left}" ]"#));
        assert!(d.contains("exit 1"));
        assert!(d.contains("setcap cap_setuid+ep /usr/bin/newuidmap"));
        assert!(d.contains("setcap cap_setgid+ep /usr/bin/newgidmap"));
        assert!(d.contains("libcap2-bin"), "setcap comes from libcap2-bin");
        assert!(
            d.contains("--add-subuids"),
            "rootless podman needs a subuid range"
        );
        assert!(d.contains("/etc/containers/nodocker"));
        assert!(
            !d.contains("fuse-overlayfs"),
            "native overlay only (ADR 0010)"
        );
    }

    /// The layer creates `~/.local/share`, which the base does not have; the
    /// vibe layer later writes there as the sandbox user, so every created
    /// directory must be owned by that user, not left root-owned by `mkdir -p`.
    #[test]
    fn docker_layer_owns_every_home_directory_it_creates() {
        let d = find("docker").map_or("", |t| t.dockerfile);
        assert!(!d.contains("mkdir -p \"/home/${MH_USER}"));
        let owned = d
            .lines()
            .skip_while(|l| !l.contains("install -d -o \"${MH_USER}\""))
            .skip(1)
            .map(str::trim)
            .take_while(|l| l.starts_with("\"/home/${MH_USER}/"))
            .map(|l| l.trim_end_matches(" \\"))
            .collect::<Vec<_>>();
        assert_eq!(
            owned,
            vec![
                "\"/home/${MH_USER}/.local/share\"",
                "\"/home/${MH_USER}/.local/share/containers\"",
                "\"/home/${MH_USER}/.local/share/containers/storage\"",
            ]
        );
    }

    /// The twg layer checks both downloads, keeps `twg-setup` away from the
    /// agent, puts twg behind the cloud shim and turns telemetry off; the
    /// allowlist carries the API and login hosts, never all of a tenant domain.
    #[test]
    fn twg_layer_is_pinned_shimmed_and_quiet() {
        let t = find("twg").map_or("", |t| t.dockerfile);
        assert_eq!(t.matches("sha256sum -c -").count(), 2);
        assert!(t.contains("twg-linux-${a}-v${TWG_VERSION}"));
        assert!(t.contains("/usr/local/share/mistral_here/twg-skills/twg-setup"));
        assert!(t.contains("shims/twg"));
        assert!(t.contains("ENV DO_NOT_TRACK=1"));
        assert!(t.contains("\"/home/${MH_USER}/.config/twg\""));
        assert_eq!(canonical("atlassian"), Some("twg"));
        let chain = resolve(&["twg".to_string()]).unwrap_or_default();
        let d = domains(&chain);
        for host in [
            "api.atlassian.com",
            "id.atlassian.com",
            "teamwork-graph.atlassian.com",
            "api.bitbucket.org",
        ] {
            assert!(d.contains(&host.to_string()), "{host}");
        }
        assert!(
            !d.iter()
                .any(|h| h == "atlassian.net" || h == "atlassian.com")
        );
        assert_eq!(credentials(&chain), vec![("~/.config/twg", ".config/twg")]);
    }

    #[test]
    fn domains_include_base_and_toolchain_hosts() {
        let chain = resolve(&["rust".to_string()]).unwrap_or_default();
        let d = domains(&chain);
        assert!(d.contains(&"api.mistral.ai".to_string()));
        assert!(d.contains(&"static.crates.io".to_string()));
    }

    #[test]
    fn every_copied_file_is_in_the_build_context() {
        for t in TOOLCHAINS {
            for line in t.dockerfile.lines() {
                let Some(rest) = line.trim().strip_prefix("COPY ") else {
                    continue;
                };
                let words: Vec<&str> = rest.split_whitespace().collect();
                let sources = &words[..words.len() - 1];
                for src in sources {
                    assert!(
                        t.files.iter().any(|(name, _)| name == src),
                        "{}: COPY {src} is not in its files",
                        t.name
                    );
                }
            }
            for (name, content) in t.files {
                assert!(!content.is_empty(), "{}: {name} is empty", t.name);
                assert!(
                    t.dockerfile.contains(name),
                    "{}: {name} is shipped but never copied",
                    t.name
                );
            }
        }
    }

    #[test]
    fn pip_and_npm_install_only_locked_packages() {
        for t in TOOLCHAINS {
            for line in t.dockerfile.lines() {
                if line.contains("pip install") {
                    assert!(
                        line.contains("--require-hashes") && line.contains("--no-deps"),
                        "{}: {line}",
                        t.name
                    );
                }
                assert!(!line.contains("npm install"), "{}: {line}", t.name);
                let piped_into_shell = line.split('|').skip(1).any(|cmd| {
                    let cmd = cmd.trim_start();
                    ["sh", "bash"]
                        .iter()
                        .any(|sh| cmd == *sh || cmd.starts_with(&format!("{sh} ")))
                });
                assert!(!piped_into_shell, "{}: {line}", t.name);
            }
        }
        for (name, content) in TOOLCHAINS.iter().flat_map(|t| t.files) {
            if name.ends_with("requirements.txt") {
                assert!(content.contains("--hash=sha256:"), "{name}");
            }
        }
    }
}
