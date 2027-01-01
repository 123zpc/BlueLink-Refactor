#!/usr/bin/env bash
# BlueLink macOS (Apple Silicon) 一键安装 / 更新脚本
# 用法：
#   curl -fsSL https://raw.githubusercontent.com/123zpc/BlueLink-Refactor/main/scripts/install-macos.sh | bash
# 可选环境变量：
#   BLUELINK_VERSION=v1.5.2   指定安装版本（默认自动安装最新正式版）
#   BLUELINK_INSTALL_DIR=...  指定安装目录（默认 /Applications，无写权限时回落 ~/Applications）
#   BLUELINK_NO_OPEN=1        安装完成后不自动打开应用

set -euo pipefail

REPO="123zpc/BlueLink-Refactor"
APP_NAME="BlueLink.app"
PROC_NAME="bluelink-app"
WORK_DIR=""
MNT_DIR=""
STAGING_APP=""

info()  { printf '\033[1;34m[BlueLink]\033[0m %s\n' "$*"; }
ok()    { printf '\033[1;32m[BlueLink]\033[0m %s\n' "$*"; }
warn()  { printf '\033[1;33m[BlueLink]\033[0m %s\n' "$*"; }
error() { printf '\033[1;31m[BlueLink]\033[0m %s\n' "$*" >&2; exit 1; }

cleanup() {
  if [ -n "$MNT_DIR" ] && [ -d "$MNT_DIR" ]; then
    hdiutil detach "$MNT_DIR" -force >/dev/null 2>&1 || true
  fi
  if [ -n "$STAGING_APP" ] && [ -d "$STAGING_APP" ]; then
    rm -rf "$STAGING_APP" >/dev/null 2>&1 || true
  fi
  if [ -n "$WORK_DIR" ] && [ -d "$WORK_DIR" ]; then
    rm -rf "$WORK_DIR" >/dev/null 2>&1 || true
  fi
}

trap cleanup EXIT

main() {
  # 1. 平台与芯片检查（仅支持 Apple Silicon macOS 11+）
  if [ "$(uname -s)" != "Darwin" ]; then
    error "此脚本仅用于 macOS（当前系统：$(uname -s)）。"
  fi

  local arch
  arch="$(uname -m)"
  if [ "$arch" != "arm64" ]; then
    error "当前仅提供 Apple Silicon（M1/M2/M3/M4，arm64）安装包，检测到架构：${arch}。"
  fi

  # 2. 解析目标版本（走 releases/latest 重定向，不消耗 GitHub API 匿名限额）
  local tag ver dmg_url effective_url
  if [ -n "${BLUELINK_VERSION:-}" ]; then
    tag="${BLUELINK_VERSION}"
    case "$tag" in
      v*) ;;
      *)  tag="v${tag}" ;;
    esac
  else
    info "正在获取最新版本..."
    effective_url="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest")" \
      || error "无法连接 GitHub 获取最新版本，请检查网络或代理设置。"
    tag="${effective_url##*/}"
  fi

  case "$tag" in
    v[0-9]*) ;;
    *) error "解析版本号失败（得到：${tag}），可尝试设置 BLUELINK_VERSION=v1.5.2 重试。" ;;
  esac
  ver="${tag#v}"
  dmg_url="https://github.com/${REPO}/releases/download/${tag}/BlueLink_${ver}_aarch64.dmg"

  # 3. 准备临时目录
  local dmg_file
  WORK_DIR="$(mktemp -d /tmp/bluelink-install.XXXXXX)"
  dmg_file="${WORK_DIR}/BlueLink_${ver}_aarch64.dmg"
  MNT_DIR="${WORK_DIR}/mnt"
  mkdir -p "$MNT_DIR"

  # 4. 下载并校验 DMG
  info "正在下载 BlueLink ${tag}（Apple Silicon）..."
  curl -fL --progress-bar --retry 3 --retry-delay 2 "$dmg_url" -o "$dmg_file" \
    || error "下载失败：${dmg_url}"

  info "正在校验安装包完整性..."
  hdiutil verify "$dmg_file" >/dev/null \
    || error "DMG 镜像校验失败，下载可能不完整，请重试。"

  # 5. 只读挂载 DMG 并校验应用签名
  hdiutil attach -nobrowse -readonly -mountpoint "$MNT_DIR" "$dmg_file" >/dev/null \
    || error "挂载 DMG 失败。"

  if [ ! -d "${MNT_DIR}/${APP_NAME}" ]; then
    error "DMG 内未找到 ${APP_NAME}。"
  fi

  codesign --verify --deep --strict "${MNT_DIR}/${APP_NAME}" \
    || error "应用签名完整性校验失败，已中止安装。"

  # 6. 确定安装目录（默认 /Applications，无写权限时回落 ~/Applications）
  local install_dir dest_app
  if [ -n "${BLUELINK_INSTALL_DIR:-}" ]; then
    install_dir="${BLUELINK_INSTALL_DIR}"
    mkdir -p "$install_dir"
  elif [ -w "/Applications" ]; then
    install_dir="/Applications"
  else
    install_dir="${HOME}/Applications"
    mkdir -p "$install_dir"
    warn "/Applications 无写入权限，将安装到 ${install_dir}"
  fi
  dest_app="${install_dir}/${APP_NAME}"
  STAGING_APP="${install_dir}/.${APP_NAME}.new.$$"

  # 7. 若已有运行中的 BlueLink，先退出避免覆盖冲突
  if pgrep -x "$PROC_NAME" >/dev/null 2>&1; then
    info "检测到正在运行的 BlueLink，正在关闭旧进程..."
    osascript -e 'tell application "BlueLink" to quit' >/dev/null 2>&1 || true
    sleep 1
    if pgrep -x "$PROC_NAME" >/dev/null 2>&1; then
      pkill -x "$PROC_NAME" >/dev/null 2>&1 || true
      sleep 1
    fi
  fi

  # 8. 拷贝至暂存目录 → 清理隔离属性 → 原子替换旧版
  info "正在安装到 ${dest_app} ..."
  rm -rf "$STAGING_APP"
  ditto "${MNT_DIR}/${APP_NAME}" "$STAGING_APP"
  xattr -dr com.apple.quarantine "$STAGING_APP" 2>/dev/null || true

  if [ -d "$dest_app" ]; then
    rm -rf "$dest_app"
  fi
  mv "$STAGING_APP" "$dest_app"
  STAGING_APP=""
  xattr -dr com.apple.quarantine "$dest_app" 2>/dev/null || true

  codesign --verify --deep --strict "$dest_app" \
    || error "安装后签名校验失败，请重试。"

  ok "BlueLink ${tag} 已安装到 ${dest_app}！"
  echo ""
  echo "使用提示："
  echo "  1. 首次启动请在系统弹窗中允许 BlueLink 使用蓝牙权限。"
  echo "  2. Mac ↔ Mac 可直接通过 BLE 互连；"
  echo "     Mac ↔ Windows 互连时，请先在 Windows 端开启「设置 → 开发者模式」并重启，将蓝牙通道切到 BLE。"

  if [ "${BLUELINK_NO_OPEN:-0}" != "1" ]; then
    echo ""
    info "正在启动 BlueLink..."
    open "$dest_app"
  fi
}

main "$@"
