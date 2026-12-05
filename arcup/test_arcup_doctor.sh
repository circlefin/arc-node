#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

set --
ARCUP_SKIP_MAIN=1
# shellcheck source=/dev/null
source "$ROOT_DIR/arcup/arcup"
GITHUB_AUTH_TOKEN=""
CURL_HEADERS=()

TEST_TMP="$(mktemp -d)"
cleanup() {
    rm -rf "$TEST_TMP"
}
trap cleanup EXIT

pass() {
    printf 'ok - %s\n' "$1"
}

fail() {
    printf 'not ok - %s\n' "$1" >&2
    exit 1
}

write_repo_curl() {
    local dest="$1"
    cat > "$dest" <<EOF
#!/usr/bin/env bash
set -euo pipefail
out=""
url=""
while [[ \$# -gt 0 ]]; do
    case "\$1" in
        -o)
            out="\$2"
            shift 2
            ;;
        --retry | --retry-delay | --connect-timeout | --max-time)
            shift 2
            ;;
        -*)
            shift
            ;;
        *)
            url="\$1"
            shift
            ;;
    esac
done
case "\$url" in
    https://raw.githubusercontent.com/circlefin/arc-node/main/arcup/arcup)
        if [[ "\${ARCUP_CURL_STUB_ARCUP:-}" == "1" ]]; then
            printf '%s\n' '#!/usr/bin/env bash' 'exit 0' > "\$out"
            chmod 755 "\$out"
            exit 0
        fi
        cp "$ROOT_DIR/arcup/arcup" "\$out"
        ;;
    https://raw.githubusercontent.com/circlefin/arc-node/main/arcup/*)
        rel="\${url#https://raw.githubusercontent.com/circlefin/arc-node/main/arcup/}"
        cp "$ROOT_DIR/arcup/\$rel" "\$out"
        ;;
    *)
        printf 'unexpected curl URL: %s\n' "\$url" >&2
        exit 22
        ;;
esac
EOF
    chmod 755 "$dest"
}

test_doctor_dispatch_help() {
    local out="$TEST_TMP/doctor-help.out"
    if ! "$ROOT_DIR/arcup/arcup" doctor --help >"$out" 2>&1; then
        cat "$out" >&2
        fail "arcup doctor --help exits 0"
    fi
    if ! grep -q "Read-only Arc validator health diagnostic" "$out"; then
        cat "$out" >&2
        fail "arcup doctor --help shows doctor usage"
    fi
    pass "arcup doctor --help dispatches to companion"
}

test_doctor_missing_python() {
    local out="$TEST_TMP/doctor-no-python.out"

    if (
        require_command() {
            if [[ "$1" == "python3" ]]; then
                error "python3 not found. arcup doctor requires Python 3.10+."
            fi
            if ! command -v "$1" >/dev/null 2>&1; then
                error "$2"
            fi
        }
        require_python310
    ) >"$out" 2>&1; then
        cat "$out" >&2
        fail "arcup doctor fails without python3"
    fi
    if ! grep -qi "python3 not found" "$out"; then
        cat "$out" >&2
        fail "arcup doctor fails without python3"
    fi
    pass "arcup doctor fails without python3"
}

test_doctor_missing_companion() {
    local isolated="$TEST_TMP/isolated-arcup"
    local out="$TEST_TMP/doctor-missing.out"
    mkdir -p "$isolated"
    cp "$ROOT_DIR/arcup/arcup" "$isolated/arcup"
    chmod 755 "$isolated/arcup"

    if (
        ARC_BIN_DIR="$isolated" \
        "$isolated/arcup" doctor --help
    ) >"$out" 2>&1; then
        cat "$out" >&2
        fail "arcup doctor fails when companion is missing"
    fi
    if ! grep -q "doctor.py not found" "$out"; then
        cat "$out" >&2
        fail "arcup doctor fails when companion is missing"
    fi
    pass "arcup doctor fails when companion is missing"
}

test_bootstrap_installs_doctor() {
    local fakebin="$TEST_TMP/bootstrap-fakebin"
    local install_home="$TEST_TMP/bootstrap-home"
    local out="$TEST_TMP/bootstrap.out"
    mkdir -p "$fakebin" "$install_home"
    write_repo_curl "$fakebin/curl"

    if ! (
        PATH="$fakebin:/usr/bin:/bin"
        ARC_HOME="$install_home"
        ARC_BIN_DIR="$install_home/bin"
        ARCUP_CURL_STUB_ARCUP=1
        ARCUP_INSTALL_SKIP_MAIN=1
        # shellcheck source=/dev/null
        source "$ROOT_DIR/arcup/install"
        main
    ) >"$out" 2>&1; then
        cat "$out" >&2
        fail "bootstrap installs doctor companion"
    fi

    [[ -x "$install_home/bin/arcup" ]] || fail "bootstrap installs doctor companion"
    [[ -x "$install_home/bin/doctor.py" ]] || fail "bootstrap installs doctor companion"
    local rel
    for rel in "${DOCTOR_RELPATHS[@]}"; do
        [[ -f "$install_home/bin/$rel" ]] || fail "bootstrap installs doctor companion"
    done
    pass "bootstrap installs doctor companion"
}

test_self_update_refreshes_doctor() {
    local fakebin="$TEST_TMP/self-update-fakebin"
    local install_home="$TEST_TMP/self-update-home"
    local out="$TEST_TMP/self-update.out"
    mkdir -p "$fakebin" "$install_home/bin"
    cp "$ROOT_DIR/arcup/arcup" "$install_home/bin/arcup"
    chmod 755 "$install_home/bin/arcup"
    write_repo_curl "$fakebin/curl"

    if ! (
        PATH="$fakebin:/usr/bin:/bin" \
        ARC_HOME="$install_home" \
        ARC_BIN_DIR="$install_home/bin" \
        "$install_home/bin/arcup" --self-update
    ) >"$out" 2>&1; then
        cat "$out" >&2
        fail "self-update refreshes doctor companion"
    fi

    [[ -f "$install_home/bin/doctor.py" ]] || fail "self-update refreshes doctor companion"
    local rel
    for rel in "${DOCTOR_RELPATHS[@]}"; do
        [[ -f "$install_home/bin/$rel" ]] || fail "self-update refreshes doctor companion"
    done
    pass "self-update refreshes doctor companion"
}

test_uninstall_removes_doctor() {
    local install_home="$TEST_TMP/uninstall-home"
    local out="$TEST_TMP/uninstall.out"
    mkdir -p "$install_home/bin/libdoctor"
    printf 'arcup\n' > "$install_home/bin/arcup"
    printf 'doctor\n' > "$install_home/bin/doctor.py"
    printf 'lib\n' > "$install_home/bin/libdoctor/models.py"
    printf 'env\n' > "$install_home/env"

    if ! (
        ARC_DIR="$install_home"
        BIN_DIR="$install_home/bin"
        ARCUP_BIN_PATH="$install_home/bin/arcup"
        ARCUP_DOCTOR_PATH="$install_home/bin/doctor.py"
        printf 'y\n' | uninstall
    ) >"$out" 2>&1; then
        cat "$out" >&2
        fail "uninstall removes doctor companion"
    fi

    [[ ! -e "$install_home/bin/doctor.py" ]] || fail "uninstall removes doctor companion"
    [[ ! -e "$install_home/bin/libdoctor" ]] || fail "uninstall removes doctor companion"
    [[ ! -e "$install_home/bin/arcup" ]] || fail "uninstall removes doctor companion"
    pass "uninstall removes doctor companion"
}

test_doctor_old_python() {
    local fakebin="$TEST_TMP/old-python"
    local out="$TEST_TMP/doctor-old-python.out"
    mkdir -p "$fakebin"
    cat > "$fakebin/python3" <<'EOF'
#!/usr/bin/env bash
if [[ "${1:-}" == "--version" ]]; then
    echo "Python 3.9.18"
    exit 0
fi
exit 1
EOF
    chmod 755 "$fakebin/python3"

    if (
        PATH="$fakebin:/usr/bin:/bin"
        require_python310
    ) >"$out" 2>&1; then
        cat "$out" >&2
        fail "arcup doctor rejects Python older than 3.10"
    fi
    if ! grep -q "Python 3.10+" "$out"; then
        cat "$out" >&2
        fail "arcup doctor rejects Python older than 3.10"
    fi
    pass "arcup doctor rejects Python older than 3.10"
}

relpaths_from() {
    awk '
        /^DOCTOR_RELPATHS=\(/ {flag=1; next}
        flag && /^\)/ {flag=0; next}
        flag { gsub(/^[ \t]+|[ \t]+$/, ""); print }
    ' "$1"
}

test_doctor_relpaths_match() {
    local from_arcup from_install
    from_arcup="$(relpaths_from "$ROOT_DIR/arcup/arcup")"
    from_install="$(relpaths_from "$ROOT_DIR/arcup/install")"
    if [[ "$from_arcup" != "$from_install" ]]; then
        printf 'arcup:\n%s\ninstall:\n%s\n' "$from_arcup" "$from_install" >&2
        fail "DOCTOR_RELPATHS matches between arcup and install"
    fi
    local listed expected
    listed="$(printf '%s\n' "$from_arcup" | sort)"
    expected="$(
        {
            printf '%s\n' doctor.py
            find "$ROOT_DIR/arcup/libdoctor" -name '*.py' | sed "s|^$ROOT_DIR/arcup/||"
        } | sort
    )"
    if [[ "$listed" != "$expected" ]]; then
        printf 'listed:\n%s\nexpected:\n%s\n' "$listed" "$expected" >&2
        fail "DOCTOR_RELPATHS covers doctor.py and libdoctor"
    fi
    pass "DOCTOR_RELPATHS matches and covers libdoctor"
}

test_doctor_dispatch_help
test_doctor_missing_python
test_doctor_old_python
test_doctor_missing_companion
test_bootstrap_installs_doctor
test_self_update_refreshes_doctor
test_uninstall_removes_doctor
test_doctor_relpaths_match
