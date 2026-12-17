# Schorl Quest 3 LAN (Wi-Fi) ペアリング

Quest 3 を USB ケーブル無しで nixos の Schorl cockpit へつなぐ手順。経路は
`schorl-native` が指定 LAN インタフェース (nixos では `enp4s0`、`192.168.11.10/24`)
に開ける TCP `27189` で、UDP `27190` のビーコンで host を自動発見する。LAN は
TLS 1.3 のみ・クライアント証明書必須の相互認証 (`crates/schorl/src/native_lan.rs`)。
video・input とも相互認証済みの peer 宛てだけ (spec `schorl-native-cockpit@0.1` の
`lan.video_peer` / `lan.input_peer`)。

構成要素:

- **Minamorl Home Root CA** — 家で一つの私設 root CA (machines repo の
  `stacks/house-pki`。正本の鍵は nixos の credstore、控えは tau)。
- **Schorl LAN Intermediate CA** — root から出た Schorl 専用の中間。host と
  Quest の証明書はこれが発行する。
- **host 証明書** — nixos の `SCHORL_TLS_CERT` / `SCHORL_TLS_KEY`。SAN に
  `192.168.11.10` と host 名。chain は [leaf, 中間, root]。
- **Quest クライアント証明書 (PKCS#12)** — Android KeyChain へ入れる。
  chain に中間と root を含む (`LanTls.kt` が chain ≥ 2 と自己署名 root を検査する)。
- **`schorl-lan.env`** — `SCHORL_TLS_CERT` / `SCHORL_TLS_KEY` /
  `SCHORL_TLS_CLIENT_CA` (中間のみ) の絶対パスを書いた EnvironmentFile。
  `schorl-cockpit.sh up --lan-interface` に `SCHORL_TLS_ENV_FILE` で渡す。
  host の LAN 受入は Schorl の中間にだけ信頼を置くので、範囲は Schorl の部分木に限られる。

## 1. 証明書の発行 (家の PKI から)

家の私設証明書は **Minamorl Home Root CA** からだけ出す (machines repo の
`stacks/house-pki`。2026-12-17「証明書は一箇所でまとめて管理したらどう」より)。
Schorl はそこから出た **Schorl LAN Intermediate CA** を受ける:

```sh
# machines repo で (root)。中間を一度だけ発行し、実行時の材料を schorl の状態ディレクトリへ:
sudo stacks/house-pki/house-pki.sh init-root
sudo stacks/house-pki/house-pki.sh issue-intermediate schorl-lan 'Schorl LAN Intermediate CA' \
    --runtime-copy ~/.local/state/schorl/lan-tls
sudo chown minamorl:users ~/.local/state/schorl/lan-tls/schorl-lan-intermediate.key.pem
```

leaf (host と Quest クライアント) はこの repo のスクリプトから出す。秘密を repo に
置かず、出力先は host の状態ディレクトリ (`~/.local/state/schorl/lan-tls/`):

```sh
SCHORL_LAN_CLIENT_P12_PASSWORD='<導入パスワード>' \
SCHORL_LAN_HOST_IP=192.168.11.10 SCHORL_LAN_HOST_NAME=nixos \
SCHORL_LAN_CLIENT_NAME=schorl-quest \
SCHORL_LAN_ROOT_CERT=/etc/house-pki/house-root-ca.crt \
SCHORL_LAN_INTERMEDIATE_CERT=~/.local/state/schorl/lan-tls/schorl-lan-intermediate.crt \
SCHORL_LAN_INTERMEDIATE_KEY=~/.local/state/schorl/lan-tls/schorl-lan-intermediate.key.pem \
scripts/make-quest-lan-tls.sh ~/.local/state/schorl/lan-tls
```

chain の形: `SCHORL_TLS_CERT` は [host leaf, 中間, root] の 3 枚。Quest の PKCS#12
も [client leaf, 中間, root]。Quest 側のアプリ (LanTls) は chain の最後の自己署名
root を錨にする。host 側の `SCHORL_TLS_CLIENT_CA` は**中間だけ**なので、LAN への
受入は Schorl の部分木に限られる。

スクリプトの検証項目: chain の verify、SAN・EKU、PKCS#12 の中身 (3 枚と最後が
自己署名 root)、鍵と証明書の一致、すべてのファイルを 0600。PKCS#12 は Android 12
(Quest 3) 向けに `-legacy` (PBES1/3DES) で出す。`SCHORL_LAN_INTERMEDIATE_*` を
渡さなければ試験用の単独 CA を作る (CI はこちらで回す)。

## 2. 正本を credstore へ (root)

秘密は、APK 署名鍵 (`schorl-quest-signing.jks`) と同じ方式で各 host の systemd
暗号化資格情報へ。暗号化は各 host の鍵で個別に行い、秘密をそのまま転送しない。
名前は英数と `-`/`_` だけ。root・中間の鍵の正本は `stacks/house-pki` の手順で入る
(`house-root-key`・`schorl-lan-intermediate-key`)。この repo の分は:

```sh
cd ~/.local/state/schorl/lan-tls
sudo systemd-creds encrypt --name=schorl-lan-host-key host.key.pem \
  /etc/credstore.encrypted/schorl-lan-host-key.creds
sudo systemd-creds encrypt --name=schorl-lan-quest-client-p12 quest-client.p12 \
  /etc/credstore.encrypted/schorl-lan-quest-client-p12.creds
sudo systemd-creds encrypt --name=schorl-lan-quest-p12-password <パスワードの一時ファイル> \
  /etc/credstore.encrypted/schorl-lan-quest-p12-password.creds
sudo chmod 600 /etc/credstore.encrypted/schorl-lan-*.creds
```

tau (控え) は秘密を tau へ送ってから tau 上で同じ `systemd-creds encrypt` を tau 自身の
host 鍵で行う。復元の確認:

```sh
sudo systemd-creds decrypt --name=schorl-lan-host-key \
  /etc/credstore.encrypted/schorl-lan-host-key.creds | sha256sum   # host.key.pem と一致
```

導入パスワードは credstore と結衣の受け渡しでのみ扱い、repo・文書には書かない。
Quest への導入が済んだら、ランタイムの `quest-client.p12` は削除してよい (正本は credstore)。

## 3. 事前確認

```sh
# 設定の検証 (ポートを取らない・表示も変えない):
SCHORL_TLS_CERT=~/.local/state/schorl/lan-tls/host.crt.pem \
SCHORL_TLS_KEY=~/.local/state/schorl/lan-tls/host.key.pem \
SCHORL_TLS_CLIENT_CA=~/.local/state/schorl/lan-tls/ca.crt.pem \
target/release/schorl-native --check-lan-config --bind 192.168.11.10:27189 --lan-interface enp4s0
```

firewall は `/etc/nixos/host.nix` が `enp4s0` の TCP 27189 / UDP 27190 だけを宣言
している (spec pin `lan.nixos_declaration`)。実 ruleset の確認:

```sh
sudo iptables-save | grep -E 'dport (27189|27190)'
# -A nixos-fw -i enp4s0 -p tcp -m tcp --dport 27189 -j nixos-fw-accept
# -A nixos-fw -i enp4s0 -p udp -m udp --dport 27190 -j nixos-fw-accept
```

## 4. host の LAN 起動

**初回は `--hide-physical` を使わない** (物理画面を出したまま試す。spec の復帰 pin
に沿い、4K 復帰を確認できないときは仮想出力を保持)。

```sh
SCHORL_TLS_ENV_FILE=$HOME/.local/state/schorl/lan-tls/schorl-lan.env \
scripts/schorl-cockpit.sh up --bind 192.168.11.10:27189 --lan-interface enp4s0 --side right
```

`up` は最初に `--check-lan-config` を通してから仮想パネルを立てる。単面ミラー
だけ (仮想パネル無し) で良いときは `schorl-native` を直接:

```sh
SCHORL_TLS_CERT=… SCHORL_TLS_KEY=… SCHORL_TLS_CLIENT_CA=… \
target/release/schorl-native --bind 192.168.11.10:27189 --lan-interface enp4s0 \
  --mirror-output HDMI-A-1 --encoder x264 --qp 16 --shader shaders/pure_black_desktop.frag
```

注意: `schorl-native` は常に USB 側も同じポートで `127.0.0.1:<port>` を開ける。
`127.0.0.1:27189` を既存配信が使っているときは、既存を止めるかポートを変える
(ビーコンは実際の TCP ポートを広告するので、Quest 側の自動発見はどちらでも機能)。

## 5. Quest へのクライアント証明書の配布 (USB をつないだとき)

Quest が今 USB にも Wi-Fi にもつながっていないときは、次に USB をつないだときに:

```sh
adb -s 2G0YC5ZG5V0BVF push ~/.local/state/schorl/lan-tls/quest-client.p12 \
  /sdcard/Download/schorl-quest-lan.p12
# ペア選択ダイアログを出す (Schorl アプリが alias を保存する):
adb -s 2G0YC5ZG5V0BVF shell am start -n dev.minamorl.schorl.quest/.MainActivity --ez pair_lan true
```

かぶった Quest の中で:
1. 設定から「証明書 / certificate」を検索し、ストレージからインストール
   (開かない場合は `adb shell am start -a android.credentials.INSTALL`)。
   ファイルは `Download/schorl-quest-lan.p12`。名前は任意 (例: `Schorl LAN`)。
   パスワードは結衣がその場で渡す (credstore 由来)。
2. Schorl のペア選択ダイアログ (上の `pair_lan` 起動) で `Schorl LAN` を選ぶ。

導入が済んだら host 側の `quest-client.p12` は削除してよい (正本は credstore)。

## 6. 装着受け入れ (かぶったまま上から押すだけ)

1. Quest を家の Wi-Fi (192.168.11.x) に入れる。
2. USB を抜く。Schorl アプリを開く。保存済み LAN IP / UDP ビーコンで host を見つけて
   接続する (数秒)。
3. 三面が見えるか。正面・側面・下段で違う内容が出ているか。
4. 頭を左右に振っても主画面が部屋の同じ場所に留まるか。B / Y で正面へ戻るか。
5. コントローラのレーザー・トリガーが host の窓へ届くか。
6. 全画面の縁がちらつかないか (`mirror.fullscreen_edge`)。
7. 終わったらアプリを閉じ、host 側の接続切断を `schorl-native --ctl status` で確認。
   物理画面が 4K・120Hz のままか確認する。おかしければ
   `HDMI-A-1-recovery.md` の手順で戻す。

## 7. 停止

```sh
scripts/schorl-cockpit.sh down            # 仮想パネルを立てた場合
# 直接起動した場合は対象プロセスを止める
```

LAN に口を開けたまま放置しない。UDP ビーコンも host を止めれば消える。

## まだ残っているもの

- 無線での実機確認 (上の 5〜6) は一度も通していない。
- 4K 自動復帰は現行 Hyprland では保留中 (IPC で出力の世代と表示切替を一体に
  照合できない)。初回は物理画面を出したまま試す。
- 統合は draft (#4/#5/#6) のまま。base 枝の必須チェック定義が決まれば本番へ。
