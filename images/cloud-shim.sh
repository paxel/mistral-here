#!/usr/bin/env bash
# mistral_here cloud shim. Installed as symlinks in
# /usr/local/lib/mistral_here/shims, which is first on PATH, for kubectl, helm,
# terraform, aws, gcloud and az, and by the twg layer for twg.
#
# none : the tool runs, but no credentials are mounted, so there is nothing
#        live to reach. Passthrough.
# ro   : allow read verbs only. `kubectl exec` and `port-forward` are denied
#        because they are arbitrary code execution and a network bridge.
# full : passthrough.
#
# Like the git shim in `commit` mode this is a guard rail, not a boundary: the
# real binary can be called by its absolute path. Actual enforcement is RBAC or
# IAM on the user's side (ADR 0005).
set -u
SHIM_DIR=/usr/local/lib/mistral_here/shims
name="$(basename "$0")"
mode="$(cat /etc/mistral_here/cloud_mode 2>/dev/null || echo none)"

# The real binary is whatever comes next on PATH once the shim directory is out.
clean_path="$(printf '%s' "${PATH}" | tr ':' '\n' | grep -v -x "${SHIM_DIR}" | paste -sd: -)"
REAL="$(PATH="${clean_path}" command -v "${name}" 2>/dev/null || true)"
if [ -z "${REAL}" ]; then
  echo "mistral_here: ${name} is not installed in this image; enable its toolchain" >&2
  exit 127
fi

if [ "${mode}" != "ro" ]; then
  exec "${REAL}" "$@"
fi

in_list() {
  needle="$1"
  shift
  for w in $1; do
    [ "${needle}" = "${w}" ] && return 0
  done
  return 1
}

# Global flags of kubectl and helm that take their value as the next word, so
# that value is not mistaken for the verb (`kubectl --context prod -n app get`).
kubectl_value_flags="-n --namespace --context --cluster --user --kubeconfig -s --server --token --as --as-group --as-uid --certificate-authority --client-certificate --client-key --tls-server-name --request-timeout --cache-dir --username --password --profile --profile-output -v --v --vmodule --log-flush-frequency"
helm_value_flags="-n --namespace --kube-context --kubeconfig --kube-apiserver --kube-as-user --kube-as-group --kube-ca-file --kube-tls-server-name --kube-token --burst-limit --qps --registry-config --repository-cache --repository-config"

# Prints the n-th argument that is neither a flag nor the value of one of the
# flags listed in the second argument.
nth_word() {
  n="$1"
  value_flags="$2"
  shift 2
  skip=0
  for a in "$@"; do
    if [ "${skip}" = 1 ]; then
      skip=0
      continue
    fi
    case "${a}" in
      -*=*) ;;
      -*) if in_list "${a}" "${value_flags}"; then skip=1; fi ;;
      *)
        n=$((n - 1))
        if [ "${n}" = 0 ]; then
          printf '%s' "${a}"
          return
        fi ;;
    esac
  done
}

case "${name}" in
  kubectl) value_flags="${kubectl_value_flags}" ;;
  helm) value_flags="${helm_value_flags}" ;;
  *) value_flags="" ;;
esac
verb="$(nth_word 1 "${value_flags}" "$@")"

deny() {
  echo "${name} ${verb}: denied by mistral_here (cloud mode: ro). ${1}" \
       "Start with --cloud full to lift." >&2
  exit 125
}

allowed_kubectl="get describe logs top explain api-resources api-versions version cluster-info config diff auth events wait"
allowed_helm="list get status template show history version env repo search dependency lint"
allowed_terraform="init validate fmt plan show output providers version graph state"
allowed_vendor_prefix="describe list get help version"

case "${name}" in
  kubectl)
    case "${verb}" in
      exec|port-forward|attach|cp|proxy|debug)
        deny "Arbitrary execution inside a pod is never allowed in this mode." ;;
    esac
    if [ -z "${verb}" ] || in_list "${verb}" "${allowed_kubectl}"; then
      # `kubectl config` may only read.
      if [ "${verb}" = "config" ]; then
        case "$(nth_word 2 "${kubectl_value_flags}" "$@")" in
          view|get-contexts|current-context|get-clusters|get-users|"") ;;
          *) deny "Only read subcommands of kubectl config are allowed." ;;
        esac
      fi
      exec "${REAL}" "$@"
    fi
    deny "Allowed: ${allowed_kubectl}." ;;
  helm)
    if [ -z "${verb}" ] || in_list "${verb}" "${allowed_helm}"; then
      exec "${REAL}" "$@"
    fi
    deny "Allowed: ${allowed_helm}." ;;
  terraform)
    if [ "${verb}" = "state" ]; then
      for a in "$@"; do
        case "${a}" in
          list|show|pull|terraform|state|-*) ;;
          *) deny "Only read subcommands of terraform state are allowed." ;;
        esac
      done
    fi
    if [ -z "${verb}" ] || in_list "${verb}" "${allowed_terraform}"; then
      exec "${REAL}" "$@"
    fi
    deny "Allowed: ${allowed_terraform}." ;;
  aws|gcloud|az)
    # Vendor CLIs are verb-last (`aws s3 ls`, `gcloud compute instances list`):
    # take the final word that is neither a flag nor a flag's value and accept
    # read verbs and read prefixes. A flag without `=` is taken to own the next
    # word (`--output json`); for a switch that only moves the check to an
    # earlier word.
    last=""
    skip=0
    for a in "$@"; do
      if [ "${skip}" = 1 ]; then
        skip=0
        continue
      fi
      case "${a}" in
        -*=*) ;;
        -*) skip=1 ;;
        *) last="${a}" ;;
      esac
    done
    case "${last}" in
      ls|list|describe|get|show|version|help|status|history) exec "${REAL}" "$@" ;;
      describe-*|list-*|get-*|show-*) exec "${REAL}" "$@" ;;
    esac
    if in_list "${verb}" "${allowed_vendor_prefix}"; then
      exec "${REAL}" "$@"
    fi
    deny "Allowed: commands ending in ls/list/describe/get/show." ;;
  twg)
    # twg nests nouns before the verb (`twg jira workitem get`). A command
    # runs when one of its words is a read verb and none is a write verb;
    # anything unknown is denied. Whole groups and single commands that only
    # read are accepted by their first word.
    case "${verb}" in
      ""|access|capabilities|collaborators|commits|deployments|doctor|env|focus-areas-tree|help-map|notifications|org-tree|pr-tree|recently-viewed|resolve|user-search|whoami|work-tree|workitem-tree|--help|-h|--version|version)
        exec "${REAL}" "$@" ;;
      context|csm|docs|help|integrations|meetings|people|pull-requests|responsibility|search-code|spaces|subgraph|talent|user|videos|work|completion)
        exec "${REAL}" "$@" ;;
    esac
    twg_write="create update delete edit set add remove archive unarchive restore share unshare prepare publish move link unlink join accept invite upload transition trash untrash purge copy convert watch unwatch star unstar reopen complete approve cancel clear request request-changes reject reply fill submit attach assign acknowledge unacknowledge snooze escalate close tag rename recover decline merge unapprove rerun-failed run trigger start sort migrate reset rotate-key login logout refresh switch grant revoke suspend cancel-delete default enable disable install uninstall quarantine consent setup upgrade update-check mark-complete clone bulk-edit bulk-transition create-bulk export add-favourite remove-favourite reset-columns change-owner add-label remove-label add-member remove-member delete-draft disable-public-link enable-public-link set-owner remove-request-changes submit-feedback auth"
    twg_read="get query list search describe count stats status history diff diffstat diff-line tail grep inbox url scan overview dir file me lineage validate open analytics export-status resolve-status get-public-link list-available-statuses resolve-access-link transcript latest-failure for-commit mergeability merge-status patch conflicts commits activity enabled pending snapshot thumbnail download changed deleted create-metadata update-metadata issue-types list-files manager-chain peers direct-reports manager infer sql connections schema mode available comments bulk-lookup bulk-get list-apps tree discover-skills role-assignments last-active metrics workitems capabilities"
    read=0
    skip=0
    for a in "$@"; do
      if [ "${skip}" = 1 ]; then
        skip=0
        continue
      fi
      case "${a}" in
        -*=*) continue ;;
        -*) skip=1; continue ;;
      esac
      if in_list "${a}" "${twg_write}"; then
        deny "Only read commands of twg are allowed."
      fi
      if in_list "${a}" "${twg_read}"; then
        read=1
      fi
    done
    if [ "${read}" = 1 ]; then
      exec "${REAL}" "$@"
    fi
    deny "Only read commands of twg are allowed; see \`twg help-map\` (\`*\` marks writes)." ;;
  *)
    exec "${REAL}" "$@" ;;
esac
