#!/usr/bin/env bash
# Measure the distribution build (packages.static plus its tests) with three
# methods: the nixpkgs Builder, crane.buildDepsOnly, and an sccache
# RUSTC_WRAPPER cache. Each run starts from an empty work directory with no
# target/, builds commit A with empty method caches, then builds commit B
# (A plus an application-only change) with the caches left by A.
#
# usage: bench/dist-build/run.sh REPO_URL COMMIT_A OUT_DIR [RUNS [FIRST_RUN]]
set -euo pipefail

repo=$1
commit_a=$2
out=$(realpath -m "$3")
runs=${4:-3}
first=${5:-1}
crane_ref=github:ipetkov/crane/692f7e9ef2ece8125b466f66f2af532b3edaed0d
sccache_dir=/var/cache/vug-sccache
methods=(builder crane sccache)
here=$(dirname "$(realpath "$0")")

mkdir -p "$out"
sudo mkdir -p "$sccache_dir"
sudo chmod 1777 "$sccache_dir"

expr() {
  local dir=$1 attr=$2
  printf '(import %s/variants.nix { flake = builtins.getFlake "git+file://%s"; crane = builtins.getFlake "%s"; sccacheDir = "%s"; }).%s' \
    "$here" "$dir" "$crane_ref" "$sccache_dir" "$attr"
}

out_path() {
  nix eval --impure --raw --expr "$(expr "$1" "$2").outPath"
}

forget() {
  local p
  for p in "$@"; do
    if [[ -e $p ]]; then
      nix store delete "$p" >/dev/null 2>&1 || nix store delete "$p"
    fi
  done
}

checkout() {
  local dir=$1
  git clone --quiet "$repo" "$dir"
  git -C "$dir" checkout --quiet --detach "$commit_a"
}

make_b() {
  local dir=$1
  sed -i 's|Declarative package manager and system builder\.|Declarative package manager and system builder (B).|' "$dir/src/main.rs"
  git -C "$dir" diff --quiet && { echo "commit B changed nothing" >&2; exit 1; }
  git -C "$dir" -c user.name=bench -c user.email=bench@example.invalid \
    commit --quiet -am 'bench: application-only change'
}

build() {
  local dir=$1 method=$2 log=$3 start end
  start=$(date +%s.%N)
  nix build --impure --no-link -L --option extra-sandbox-paths "$sccache_dir" \
    --expr "$(expr "$dir" "$method")" >"$log" 2>&1
  end=$(date +%s.%N)
  echo "$end - $start" | bc
}

[[ -e $out/times.tsv ]] || printf 'method\trun\tcommit\tseconds\n' >"$out/times.tsv"
for run in $(seq "$first" "$runs"); do
  for method in "${methods[@]}"; do
    work=$(mktemp -d)
    checkout "$work/a"
    checkout "$work/b"
    make_b "$work/b"
    a_out=$(out_path "$work/a" "$method")
    b_out=$(out_path "$work/b" "$method")
    deps=$(out_path "$work/a" craneDeps)
    forget "$a_out" "$b_out" "$deps"
    sudo find "$sccache_dir" -mindepth 1 -delete
    for commit in a b; do
      log="$out/$method-$run-$commit.log"
      seconds=$(build "$work/$commit" "$method" "$log")
      printf '%s\t%s\t%s\t%s\n' "$method" "$run" "$commit" "$seconds" >>"$out/times.tsv"
      echo "$method run $run commit $commit: ${seconds}s"
    done
    if [[ $method == crane ]]; then
      nix path-info --json --json-format 1 "$deps" >"$out/crane-$run-deps.json"
      nix store dump-path "$deps" | zstd -q -T0 -3 | wc -c >"$out/crane-$run-deps.zst-bytes"
    fi
    if [[ $method == sccache ]]; then
      sudo du -sb "$sccache_dir" | cut -f1 >"$out/sccache-$run-dir-bytes"
      sudo tar -C "$sccache_dir" -cf - . | zstd -q -T0 -3 | wc -c >"$out/sccache-$run-dir.zst-bytes"
    fi
    nix path-info --json --json-format 1 "$b_out" >"$out/$method-$run-b-out.json"
    forget "$a_out" "$b_out" "$deps"
    rm -rf "$work"
  done
done
