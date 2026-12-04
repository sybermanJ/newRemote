#!/bin/zsh
# 在本机 Mac 上编译并打包 macOS 桌面 App（dmg），可选上传到 GitHub Release。
# 用于 CI 的 macOS 机器排不到时手动补包；做法与 .github/workflows/build.yml 的 agent 任务一致。
#
#   scripts/mac-release.sh                 # 按本机架构出包，放到 dist-mac/
#   scripts/mac-release.sh --arch x64      # 出 Intel 包（需要 rustup target add x86_64-apple-darwin）
#   scripts/mac-release.sh --upload        # 出包后上传到 v<版本> 的 Release（需要有写权限的 gh 登录；Release 不存在则新建）
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD

arch=$(uname -m); upload=0
while [ $# -gt 0 ]; do
  case "$1" in
    --arch) arch="$2"; shift 2 ;;
    --upload) upload=1; shift ;;
    -h|--help) sed -n 2,7p "$0"; exit 0 ;;
    *) echo "未知参数：$1"; exit 2 ;;
  esac
done
case "$arch" in
  arm64|aarch64) target=aarch64-apple-darwin; name=arm64 ;;
  x64|x86_64|amd64) target=x86_64-apple-darwin; name=x64 ;;
  *) echo "不支持的架构：$arch"; exit 2 ;;
esac

ver=$(grep -m1 '^version' agent/Cargo.toml | cut -d'"' -f2)
appver=$(grep -m1 '^version' app/src-tauri/Cargo.toml | cut -d'"' -f2)
[ "$ver" = "$appver" ] || { echo "agent 版本 $ver 与 app 版本 $appver 不一致"; exit 1; }
echo "== rdesk $ver（$target），提交 $(git rev-parse --short HEAD) =="
[ -z "$(git status --porcelain -- agent app server/web)" ] || echo "注意：工作区有未提交的改动，包里会带上它们"

echo "== 编译 rdesk-agent =="
(cd agent && cargo build --release --locked --target "$target")
bin=agent/target/$target/release/rdesk-agent
if [ "$target" = "$(uname -m | sed 's/arm64/aarch64/')-apple-darwin" ]; then
  got=$("$bin" version); echo "$got"
  [[ "$got" == *"rdesk $ver "* ]] || { echo "版本不符：$got"; exit 1; }
fi

echo "== 打包 App（Tauri） =="
mkdir -p app/src-tauri/binaries
cp "$bin" "app/src-tauri/binaries/rdesk-agent-$target"
bundle=app/src-tauri/target/$target/release/bundle
# hdiutil 偶尔因临时挂载的磁盘镜像卸不掉而失败：先卸掉上次残留的，再最多试 3 次
detach_leftovers() {
  hdiutil info | awk -v p="$root/$bundle/macos/rw." '$1=="image-path" {img=($3 ~ "^" p)} img && $1 ~ /^\/dev\/disk[0-9]+$/ {print $1; img=0}' |
    while read -r d; do hdiutil detach "$d" -force >/dev/null 2>&1 || true; done
  find "$bundle/macos" -maxdepth 1 -name "rw.*.dmg" -delete 2>/dev/null || true
}
ok=0
for i in 1 2 3; do
  detach_leftovers
  if (cd app && npx -y @tauri-apps/cli@2.13.0 build --target "$target" --bundles dmg); then ok=1; break; fi
  echo "打包失败（第 $i 次），重试"; sleep 3
done
[ $ok = 1 ] || { echo "打包失败"; exit 1; }

dmg=$(ls -t "$bundle"/dmg/rdesk_*.dmg | head -1)
hdiutil verify "$dmg" >/dev/null
mkdir -p dist-mac
out_dmg=dist-mac/rdesk-desktop-macos-$name.dmg
out_bin=dist-mac/rdesk-agent-darwin-$([ $name = arm64 ] && echo arm64 || echo amd64)
cp "$dmg" "$out_dmg"; cp "$bin" "$out_bin"
(cd dist-mac && shasum -a 256 "$(basename "$out_dmg")" "$(basename "$out_bin")")
ls -la "$out_dmg" "$out_bin"

if [ $upload = 1 ]; then
  tag=v$ver
  echo "== 上传到 Release $tag =="
  gh release view "$tag" >/dev/null 2>&1 || gh release create "$tag" --target "$(git rev-parse HEAD)" --title "$tag" --generate-notes
  gh release upload "$tag" "$out_dmg" "$out_bin" --clobber
fi
echo "== 完成 =="
