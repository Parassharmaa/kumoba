---
title: アップグレードとアンインストール
description: サンドボックスを残したままインストーラーでkumobaをアップグレードし、共有ホストを事前にドレインする方法を説明します。特定のバージョンのインストールや、kumobaの完全なアンインストールもできます。
---

## アップグレードする

1. `kumobad`を停止します。起動したターミナルでCtrl+Cを押すか、`pkill -x kumobad`を実行します。
2. インストーラーをもう一度実行します:

   ```sh
   curl -fsSL https://kumoba.dev/install.sh | bash
   ```

   インストーラーはバイナリを置き換え、バージョンが変わった場合は新しいイメージをダウンロードします。サンドボックスはそのまま残ります。
3. `kumobad`を起動し直します。
4. プロジェクトで`npm install kumoba@latest`を実行し、SDKを更新します。

`kumobad`を停止すると、そのサンドボックスも停止します。systemdを使う場合は、[kumobadをサービスとして実行する](/service)に従ってユニットに`KillMode=mixed`と`TimeoutStopSec=90`を設定し、ゲストが正常に終了できるようにします。ほかのクライアントも使うホストでは、先に`kumoba drain`を実行して新しいサンドボックスの受け入れを止め、`kumoba capacity`で`"running": 0`と表示されるまで待ちます。再起動するとドレインは解除されます。再稼働前にホストを確認するには、`KUMOBAD_DRAIN_ON_START=1`を指定して`kumobad`を起動し、確認後に`kumoba undrain`を実行します。

事前に[変更履歴](/changelog)を確認します。kumobaがアルファ版の間は、マイナーバージョンの更新（0.2から0.3など）でAPIが変わることがあります。プロトコルが変わった場合は新しいイメージが必要です。

## 特定のバージョンをインストールする

```sh
curl -fsSL https://kumoba.dev/install.sh | KUMOBA_VERSION=@version@ bash
```

## アンインストールする

1. `kumobad`を停止します。
2. バイナリ、イメージ、サンドボックス、トークンが入ったディレクトリを削除します:

   ```sh
   rm -rf ~/.kumoba
   ```

3. シェルの設定ファイルから`~/.kumoba/bin`を追加する行を削除します。
