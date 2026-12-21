---
title: インストール方法
description: インストーラー、バージョン指定、リリースのtarball、Cargo、npmでkumobaを導入する方法と、ホストの動作要件を説明します。
---

[クイックスタート](/ja/getting-started)ではインストーラーを使います。以下の方法でkumobaを導入できます。

| 対象 | 手順 |
| --- | --- |
| デーモン、CLI、イメージ | `curl -fsSL https://kumoba.dev/install.sh \| bash` |
| 特定のバージョン | `bash`の前に`KUMOBA_VERSION=@version@`を指定します |
| 小さなテスト用イメージ | `KUMOBA_IMAGE=test`を指定します（5 MBのAlpine） |
| ファイルを手動で取得 | [最新リリース](https://github.com/Parassharmaa/kumoba/releases/latest)からtarballとイメージを取得し、`SHA256SUMS`で検証します |
| デーモンとCLIをソースから導入 | `cargo install kumobad` |
| NixでデーモンとCLIを導入 | `nix profile install github:Parassharmaa/kumoba`、または`nix run github:Parassharmaa/kumoba#kumobad` |
| npmでCLIを利用 | `npm install -g kumoba`、または`npx kumoba <command>` |
| TypeScript SDK | `npm install kumoba` |
| Rustライブラリ | `cargo add kumoba` |

リリースとNix flakeにはパッチ済みのlibkrun、libkrun_init、libkrunfwが含まれます。macOS版には署名済みの`kumoba-worker`と`kumoba-view-host`も含まれます。

## 動作要件

| ホスト | 必要なもの |
| --- | --- |
| macOS 14以降、Apple silicon | `brew install zstd` |
| Linux、x86_64またはarm64、glibc 2.28以降（RHEL 8、Ubuntu 20.04以降） | `/dev/kvm`への書き込み権限と`zstd`が必要です。kumobaが必要とするlibkrunのビルドはリリースに含まれています。 |

Macでlibkrun 2を使う場合は、`libkrun.2.dylib`と同じディレクトリに`libkrun_init.0.dylib`を置き、libkrunfw 6を使います。既存のlibkrun 1.xとlibkrunfw 5の組み合わせも通常の起動に使えます。ARMでLinuxサンドボックスを休止またはフォークするには、カーネルのGICv3に対応したホストと同梱のライブラリが必要です。Apple siliconではmacOS 15以降が必要です。

> [!WARNING]
> [アップグレード](/ja/guide/upgrade)の前に、休止中のゲストを元のホストで再開して作業内容をディスクに保存してください。x86_64のLinuxでローカルの保存形式に互換性がない場合、既存のディスクから起動することがあります。その場合、実行中のプロセスやメモリ上だけにあるファイルは失われます。

`default`イメージには約2 GBの空きディスク容量が必要です。リポジトリの`scripts/check-host.sh`はホストを確認し、メモリ容量から実行できるサンドボックス数の目安を表示します。

## cargo install後にワーカーへ署名する（macOS）

Linuxサンドボックスを実行するには、ワーカーにHypervisor.frameworkのエンタイトルメントが必要です。macOSサンドボックスにはVirtualization.frameworkのエンタイトルメントが必要です。リリース版には両方が含まれています。`cargo install`で導入したワーカーには、以下の手順で署名します。

```sh
cat > hvf.plist <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>com.apple.security.hypervisor</key><true/><key>com.apple.security.virtualization</key><true/></dict></plist>
PLIST
codesign --force --sign - --entitlements hvf.plist "$(which kumoba-worker)"
```

## macOSサンドボックスのライブビューエンジンをビルドする

[macOSサンドボックスのライブビュー](/ja/guide/macos#画面を見る)は、`kumoba-view-host`が配信します。`kumobad`は自身と同じディレクトリからこのプログラムを起動します。リリース版には含まれています。crates.ioでは公開していないため、`cargo install`の後はリポジトリからビルドします。

```sh
git clone https://github.com/Parassharmaa/kumoba && cd kumoba
cargo build --release -p kumoba-view
cp target/release/kumoba-view "$(dirname "$(which kumobad)")/kumoba-view-host"
```

Linuxサンドボックスでは、イメージにエンジンが含まれています。
