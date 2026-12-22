# jvm toolchain: Eclipse Temurin JDK (21, 25 or 27, picked by `jdk` in the
# config), Maven, Gradle, Kotlin, and the Eclipse JDT language server.
#
# Every download is retried and written to a file before it is unpacked: a
# retried pipe would hand tar a restarted stream, and one DNS blip must not
# throw away the rest of a long build.
ARG BASE=mistral_here:base
FROM ${BASE}
# The JDK major; mistral_here passes it and makes each major a layer of its own.
ARG JDK=21
ARG MAVEN_VERSION=3.9.16
# Gradle 9.8 is the first that runs on JDK 27 (9.1 on 25). Projects use their
# own wrapper anyway; this one is for the bare `gradle` command.
ARG GRADLE_VERSION=9.9.3
ARG KOTLIN_VERSION=2.4.20
# ARG, not ENV: build scaffolding has no business in the runtime environment.
ARG MH_CURL="curl -fsSL --proto =https --tlsv1.2 --retry 5 --retry-delay 3 --retry-all-errors --connect-timeout 20"

# One pinned Temurin release per major and architecture, each checked against
# the sha256 Adoptium publishes beside it. A patch update is a change here.
RUN arch="$(dpkg --print-architecture)"; \
    case "${JDK}-${arch}" in \
      21-amd64) rel=21.0.13.1+2; ta=x64; sum=bb8a93f9ae6e7a693b2b721e85dbeff26ae1a77447985a8d7afcdd9c7cf6222e ;; \
      21-arm64) rel=21.0.13.1+2; ta=aarch64; sum=8c72816a6b308842d5ed1f13e5826b69c567da4784f7238d7e800efa71fe54b1 ;; \
      25-amd64) rel=25.0.5.1+2; ta=x64; sum=760f91b22c3efc9bd1b64ff950598231be82928cc807e30691a0e7a2995a62c0 ;; \
      25-arm64) rel=25.0.5.1+2; ta=aarch64; sum=c37879e0d08eeb1baa69fcbb7758cd455b7b1c0ceab1e2a136ccb1713c530984 ;; \
      27-amd64) rel=27.0.1.1+4; ta=x64; sum=005e57ee860978acfeeff1be2b30f770664fe2b941e9b803c61c76992086d107 ;; \
      27-arm64) rel=27.0.1.1+4; ta=aarch64; sum=fc6986815165fc9506eb6a01ace00942f5c91c993102355ab01cea3e2de9736d ;; \
      *) echo "unsupported JDK ${JDK} on ${arch}"; exit 1 ;; \
    esac; \
    file="OpenJDK${JDK}U-jdk_${ta}_linux_hotspot_$(echo "${rel}" | tr + _).tar.gz"; \
    mkdir -p /opt/jdk \
 && ${MH_CURL} -o /tmp/jdk.tar.gz \
      "https://github.com/adoptium/temurin${JDK}-binaries/releases/download/jdk-$(echo "${rel}" | sed 's/+/%2B/')/${file}" \
 && echo "${sum}  /tmp/jdk.tar.gz" | sha256sum -c - \
 && tar -xzf /tmp/jdk.tar.gz -C /opt/jdk --strip-components=1 \
 && rm /tmp/jdk.tar.gz \
 && /opt/jdk/bin/java -version
ENV JAVA_HOME=/opt/jdk \
    PATH="/opt/jdk/bin:${PATH}"

# Company CA (ADR 0009): the base layer merged it into the system bundle; the
# JDK keeps a store of its own, so Maven and Gradle need it there as well.
RUN if [ -f /usr/local/share/ca-certificates/mistral_here.crt ]; then \
      /usr/local/lib/mistral_here/ca-jvm.sh /usr/local/share/ca-certificates/mistral_here.crt; \
    fi

# dlcdn is the Apache CDN and keeps current releases; archive.apache.org is the
# rate-limited cold storage that has everything. Try fast first.
RUN ${MH_CURL} -o /tmp/maven.tar.gz \
      "https://dlcdn.apache.org/maven/maven-3/${MAVEN_VERSION}/binaries/apache-maven-${MAVEN_VERSION}-bin.tar.gz" \
 || ${MH_CURL} -o /tmp/maven.tar.gz \
      "https://archive.apache.org/dist/maven/maven-3/${MAVEN_VERSION}/binaries/apache-maven-${MAVEN_VERSION}-bin.tar.gz"
RUN tar -xzf /tmp/maven.tar.gz -C /opt && rm /tmp/maven.tar.gz \
 && ln -s "/opt/apache-maven-${MAVEN_VERSION}" /opt/maven \
 && /opt/maven/bin/mvn -v
ENV MAVEN_HOME=/opt/maven \
    PATH="/opt/maven/bin:${PATH}"

RUN ${MH_CURL} -o /tmp/gradle.zip \
      "https://services.gradle.org/distributions/gradle-${GRADLE_VERSION}-bin.zip" \
 && unzip -q /tmp/gradle.zip -d /opt && rm /tmp/gradle.zip \
 && ln -s "/opt/gradle-${GRADLE_VERSION}" /opt/gradle \
 && /opt/gradle/bin/gradle -v
ENV GRADLE_HOME=/opt/gradle \
    PATH="/opt/gradle/bin:${PATH}"

RUN ${MH_CURL} -o /tmp/kotlin.zip \
      "https://github.com/JetBrains/kotlin/releases/download/v${KOTLIN_VERSION}/kotlin-compiler-${KOTLIN_VERSION}.zip" \
 && unzip -q /tmp/kotlin.zip -d /opt && rm /tmp/kotlin.zip \
 && /opt/kotlinc/bin/kotlinc -version
ENV PATH="/opt/kotlinc/bin:${PATH}"

# Eclipse JDT language server, for the LSP tool on .java files. The snapshot
# URL is stable; the launcher is the python script shipped in the tarball.
RUN mkdir -p /opt/jdtls \
 && ${MH_CURL} -o /tmp/jdtls.tar.gz \
      "https://download.eclipse.org/jdtls/snapshots/jdt-language-server-latest.tar.gz" \
 && tar -xzf /tmp/jdtls.tar.gz -C /opt/jdtls && rm /tmp/jdtls.tar.gz \
 && ln -s /opt/jdtls/bin/jdtls /usr/local/bin/jdtls \
 && test -x /opt/jdtls/bin/jdtls
