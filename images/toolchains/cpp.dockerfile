# syntax=docker/dockerfile:1.7
# cpp toolchain (alias `c`): the C/C++ build ecosystem around the compilers
# that base already ships via build-essential — cmake, ninja, gdb, clang with
# the clangd language server, valgrind, and Conan as package manager.
ARG BASE=mistral_here:base
FROM ${BASE}
RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt/lists,sharing=locked \
    apt-get update \
 && apt-get install -y --no-install-recommends \
      cmake ninja-build gdb clang clangd clang-format clang-tidy valgrind
# Conan and its dependencies, with hashes, from requirements.txt.
COPY requirements.txt /opt/conan-requirements.txt
RUN --mount=type=cache,target=/root/.cache/pip,sharing=locked \
    python3 -m venv /opt/conan \
 && /opt/conan/bin/pip install --require-hashes --no-deps -r /opt/conan-requirements.txt \
 && ln -s /opt/conan/bin/conan /usr/local/bin/conan \
 && cmake --version && ninja --version && clangd --version && conan --version
