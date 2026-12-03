#!/usr/bin/env bash
# qwen-ocr 附件交付脚本：固化「构建 → 按附件库约定打包 → 哈希 → 发布/待录入元数据」，
# 交付逻辑归开发者自治（平台不设构建通道），约定由本脚本收敛。
#
# 用法：
#   scripts/release.sh                  # 构建 + 打包 + 打印待录入元数据
#   GITEA_TOKEN=xxx scripts/release.sh  # 另外直接建 Gitea release 并传资产
#
# 可选 env：
#   GITEA_TOKEN    有值则调 Gitea release API（建 tag att/qwen-ocr/v<ver> + 传资产）
#   GITEA_API      Gitea API 根（缺省从 git remote 推导 https://<host>/api/v1）
#   GITEA_REPO     owner/repo（缺省从 git remote 推导）
#   TARGETS        要构建的平台（缺省 darwin-arm64；跨架构先 rustup target add）
#   PLUGIN_CONFIG  可选：消费插件仓的 mbws.config.ts 路径——给了就做版本一致性
#                  检查（附件库 name@version 不可覆写，错版会在解析期 404）
#
# 附件库约定（与 SDK resolveLibraryIndex 对齐）：archive 内 entry 在包根、
# 资产名 <name>-<version>-<platform>.tar.gz，配 .sha256 sidecar；入库后
# name@version 不可覆写——重发包必须升版本号。
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CARGO_TOML="$ROOT/Cargo.toml"
NAME="qwen-ocr"

version() { sed -nE 's/^version *= *"([^"]+)".*/\1/p' "$CARGO_TOML" | head -1; }
VERSION="$(version)"
if [ -z "$VERSION" ]; then
  echo "release: Cargo.toml 里读不到 version" >&2
  exit 1
fi

# 与消费插件 mbws.config.ts 的版本一致性（可选；对不上构建会在解析期 404）
if [ -n "${PLUGIN_CONFIG:-}" ]; then
  if [ ! -f "$PLUGIN_CONFIG" ]; then
    echo "release: PLUGIN_CONFIG 指向的文件不存在：$PLUGIN_CONFIG" >&2
    exit 1
  fi
  CONFIG_VERSION="$(tr -d '\n' < "$PLUGIN_CONFIG" | sed -nE "s/.*name: *\"$NAME\", *version: *\"([^\"]+)\".*/\1/p" | head -1)"
  if [ -n "$CONFIG_VERSION" ] && [ "$CONFIG_VERSION" != "$VERSION" ]; then
    echo "release: 版本不一致：Cargo.toml=${VERSION} ${PLUGIN_CONFIG}=${CONFIG_VERSION}（先对齐再发包）" >&2
    exit 1
  fi
fi

TARGETS="${TARGETS:-darwin-arm64}"
DIST="$ROOT/dist"
rm -rf "$DIST"; mkdir -p "$DIST"

echo "==> cargo build --release"
(cd "$ROOT" && cargo build --release)

for PLATFORM in ${TARGETS//,/ }; do
  PKG_DIR="$DIST/$PLATFORM/pkg"
  mkdir -p "$PKG_DIR"
  cp "$ROOT/target/release/$NAME" "$PKG_DIR/"
  ASSET="$DIST/$PLATFORM/$NAME-$VERSION-$PLATFORM.tar.gz"
  tar czf "$ASSET" -C "$PKG_DIR" .
  SHASUM="$(shasum -a 256 "$ASSET" | cut -d' ' -f1)"
  echo "$SHASUM" > "$ASSET.sha256"
  echo "==> ${ASSET}（sha256=${SHASUM}）"
done

# ---- Gitea release（可选）：有 token 就建 tag + 传资产 ------------------------
git_remote="$(git -C "$ROOT" remote get-url origin 2>/dev/null || true)"
detect_repo() {
  # git@host:owner/repo.git | https://host/owner/repo.git → owner/repo
  sed -E 's#^git@[^:]+:##; s#^https?://[^/]+/##; s#\.git$##' <<<"$git_remote"
}
detect_host() {
  sed -E 's#^git@([^:]+):.*#\1#; s#^https?://([^/]+)/.*#\1#' <<<"$git_remote"
}

# GitHub 与 Gitea（union 自建）双平台：建 release 的 REST 形状一致，
# 差异在 API 根与资产上传（Gitea 同主机 /api/v1 + multipart；
# GitHub api.github.com 建 + uploads.github.com 传，二进制 body）。
HOST="$(detect_host)"
if [[ "$HOST" == github.com ]]; then
  FORGE="github"
  API_DEFAULT="https://api.github.com"
else
  FORGE="gitea"
  API_DEFAULT="${HOST:+https://$HOST/api/v1}"
fi

if [ -n "${GITEA_TOKEN:-}" ]; then
  API="${GITEA_API:-$API_DEFAULT}"
  REPO="${GITEA_REPO:-$(detect_repo)}"
  if [ -z "$API" ] || [ -z "$REPO" ]; then
    echo "release: 推导不出 API/仓库（remote=$git_remote），请显式传 GITEA_API / GITEA_REPO" >&2
    exit 1
  fi
  TAG="att/$NAME/v$VERSION"
  auth=(-H "Authorization: token $GITEA_TOKEN")
  # 响应 id 提取走 JSON 解析：GitHub REST 返回多行 pretty JSON（sed|head 单行假设曾翻车），
  # Gitea 单行紧凑——python3 两边通吃。
  release_id_of() { python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])' 2>/dev/null; }
  echo "==> 创建 release ${REPO} tag=${TAG}（${FORGE}）"
  RELEASE_ID="$(curl -fsS -X POST "$API/repos/$REPO/releases" "${auth[@]}" \
    -H "Content-Type: application/json" \
    -d "{\"tag_name\":\"$TAG\",\"name\":\"$NAME $VERSION\",\"prerelease\":false}" | release_id_of || true)"
  if [ -z "$RELEASE_ID" ]; then
    # 已存在（上次跑了一半 / 手动建过）：按 tag 取回 id 续传
    RELEASE_ID="$(curl -fsS "$API/repos/$REPO/releases/tags/${TAG//\//%2F}" "${auth[@]}" | release_id_of)"
  fi
  if [ -z "$RELEASE_ID" ]; then
    echo "release: 建/取 release 失败（拿不到 id）" >&2
    exit 1
  fi
  # 已挂同名资产的跳过（重跑续传场景；注意 tar.gz 非复现构建，重跑会重新打包——
  # 资产已齐时的正确姿势是升版本号，而不是覆盖）。跳过时把 release 上真实的
  # sidecar 哈希记下来，录入元数据以它为准（本地产物哈希对不上已上传资产）。
  ASSET_INDEX="$(curl -fsS "$API/repos/$REPO/releases/$RELEASE_ID/assets" "${auth[@]}" \
    | python3 -c 'import json,sys; print("\n".join("%s\t%s" % (a["name"], a["browser_download_url"]) for a in json.load(sys.stdin)))' || true)"
  for PLATFORM in ${TARGETS//,/ }; do
    for f in "$DIST/$PLATFORM/$NAME-$VERSION-$PLATFORM.tar.gz" "$DIST/$PLATFORM/$NAME-$VERSION-$PLATFORM.tar.gz.sha256"; do
      base="$(basename "$f")"
      existing_url="$(grep -F "$base	" <<<"$ASSET_INDEX" | head -1 | cut -f2)"
      if [ -n "$existing_url" ]; then
        echo "==> 资产已存在，跳过 $base"
        if [[ "$base" == *.sha256 ]]; then
          curl -fsSL "$existing_url" "${auth[@]}" | tr -d '[:space:]' > "$DIST/$PLATFORM/effective.sha" || true
        fi
        continue
      fi
      echo "==> 上传资产 $base"
      if [ "$FORGE" = "github" ]; then
        curl -fsS -X POST "https://uploads.github.com/repos/$REPO/releases/$RELEASE_ID/assets?name=$base" \
          "${auth[@]}" -H "Content-Type: application/octet-stream" --data-binary "@$f" >/dev/null
      else
        curl -fsS -X POST "$API/repos/$REPO/releases/$RELEASE_ID/assets?name=$base" \
          "${auth[@]}" -F "attachment=@$f" >/dev/null
      fi
    done
  done
  if [ "$FORGE" = "github" ]; then
    URL="https://github.com/$REPO/releases/download/${TAG//\//%2F}/$NAME-$VERSION-darwin-arm64.tar.gz"
  else
    URL="$(sed -E 's#/api/v1$##' <<<"$API")/$REPO/releases/download/${TAG//\//%2F}/$NAME-$VERSION-darwin-arm64.tar.gz"
  fi
else
  URL="https://<host>/<owner>/<repo>/releases/download/att%2F$NAME%2Fv$VERSION/$NAME-$VERSION-darwin-arm64.tar.gz"
fi

# ---- 待录入元数据 / config url 片段 -------------------------------------------
PLATFORM="${TARGETS%%,*}"
# 录入哈希以 release 上实际资产为准：跳过上传时读回已挂 sidecar，否则用本地构建产物
if [ -s "$DIST/$PLATFORM/effective.sha" ]; then
  SHA256="$(cat "$DIST/$PLATFORM/effective.sha")"
else
  SHA256="$(cat "$DIST/$PLATFORM/$NAME-$VERSION-$PLATFORM.tar.gz.sha256")"
fi
cat <<EOF

==> 完成。附件库录入页需要的信息：
    name:      $NAME
    version:   $VERSION
    entry:     $NAME
    platform:  $PLATFORM
    sha256:    $SHA256

==> 消费插件 mbws.config.ts url 直链片段（发布到库后可删 url 只留 name/version）：
    url: { "$PLATFORM": "$URL" }

==> 提醒：附件库 name@version 不可覆写。升版本后同步更新消费插件的
    attachments: [{ name: "$NAME", version: "$VERSION" }]，可用本脚本自查：
    PLUGIN_CONFIG=<插件仓>/mbws.config.ts scripts/release.sh
EOF
