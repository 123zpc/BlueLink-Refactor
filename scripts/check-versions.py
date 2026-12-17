#!/usr/bin/env python3
"""版本号一致性检查（P2-5）。

仓库里版本号有五处，必须相同（发版时人工 bump，漏一处就会重蹈
package.json 停在 1.0.7 的覆辙）：
  1. 根 Cargo.toml [workspace.package] version（各 crate 继承它）
  2. app/tauri.conf.json "version"（打包与 updater 读它）
  3. package.json "version"（Tauri CLI 钉死版本读它所在的文件）
  4. package-lock.json "version"（根）
  5. package-lock.json packages[""].version（根包）
Cargo.lock 由 cargo check 自动同步，不在这里校验。

用法：python3 scripts/check-versions.py
成功打印一致的版本号并返回 0；不一致打印各处的值并返回 1。
CI（.github/workflows/ci.yml 的 version-check job）每推必跑。
"""

import json
import sys
import tomllib

VERSION_FILES = "Cargo.toml, app/tauri.conf.json, package.json, package-lock.json"


def main() -> int:
    with open("Cargo.toml", "rb") as f:
        v_cargo = tomllib.load(f)["workspace"]["package"]["version"]
    with open("app/tauri.conf.json", encoding="utf-8") as f:
        v_tauri = json.load(f)["version"]
    with open("package.json", encoding="utf-8") as f:
        v_pkg = json.load(f)["version"]
    with open("package-lock.json", encoding="utf-8") as f:
        lock = json.load(f)
        v_lock1 = lock["version"]
        v_lock2 = lock["packages"][""]["version"]

    versions = {
        "Cargo.toml": v_cargo,
        "app/tauri.conf.json": v_tauri,
        "package.json": v_pkg,
        'package-lock.json "version"': v_lock1,
        'package-lock.json packages[""].version': v_lock2,
    }
    for name, version in versions.items():
        print(f"{name}: {version}")
    if len(set(versions.values())) != 1:
        print(f"::error::版本号不一致: {versions}", file=sys.stderr)
        print("修法：发版 bump 时五处一起改，改完重跑本脚本。", file=sys.stderr)
        return 1
    print(f"版本号一致: {v_cargo}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
