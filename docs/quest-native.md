# Schorl Quest 3 Native Full-Dive Shader Edition

Quest 3 上で **OpenXR + OpenGL ES 3.2** をネイティブ実行し、ホストから送った **3D シェーダー（GLSL ES 3.20）** を Quest 3 の Snapdragon XR2 Gen 2 ローカルで **90 Hz** 評価しながら、Linux 側の複数 Wayland ウィンドウを **4K BT.709 2D H.264 動画アトラス（`u_atlas`）** として 3D の式の内部でサンプルする没入プログラミング環境です。

WiVRn（ホスト側両眼 3D 描画＋ステレオ動画配信）を経由しないため：
- 首振り追従・再投影は 100% Quest 3 ローカル完結（首振りグリッチ・動画ビットレート爆発が構造的に起きない）
- **文字の鮮明さ特化**: 既定 `3840x2160`（2x2 で 1080p 級 × 4 窓を無クロップ収容）、16px マクロブロック境界ガター＋半テクセルインセット、BT.709 VUI 明示、QP/CRF 16、Quest 3 側 1.25x スーパーサンプリング＋正確な sRGB EOTF＋CAS 鮮鋭化
- **TouchDeck 120FPS (VCN 3.1.2) と完全共存**: `touchdeck-usb-session.service` 稼働中は自動で `libx264` を選択（VCN 競合ゼロ、静止時はダメージ駆動で 0% CPU）
- **Linux アプリ互換 & 日本語 IME**: `wl_shm` 経路により `foot`・`schorl-launcher`・隔離 Chromium/Firefox が黒画面にならず動作。宿主の `ibus`（日本語入力）を `zwp_text_input_v3` 経由で直接転送
- **ライブシェーダーホットリロード**: `.frag` ファイルを編集・保存するだけで、VR 装着中の 3D 世界全体を即時差し替え

## 起動手順（USB 接続・1 コマンド）

既定モードは **純黒空間 (`#000000`) ＋ 実 Hyprland デスクトップ (`HDMI-A-1` 4K) ミラーモード** です。
別コンポジタや入力ダミー窓を立てないため、物理マウス（本物のカーソル込み）・物理キーボード・日本語 IME が Hyprland ネイティブのまま 100% 動作します。

1. Quest 3 を USB 接続し、ヘッドセット内で **USB デバッグ許可（常に許可）** を承認する（`adb devices` で `2G0YC... device` になることを確認）。
2. 起動スクリプトを実行：

```bash
scripts/run-quest-native.sh
```

- 対象はシリアル `2G0YC...`（Quest 3）のみ。TouchDeck タブレット（`R5GL13CQFSJ`）には一切触れません。
- TouchDeck の VCN 3.1.2 と競合しないよう、既定で CPU エンコーダ（`libx264` BT.709 `CRF 16`）を使用します。
- 実行中のライブ制御（リセンター・モニタ切替・サイズ変更・状態確認）：
  - `target/release/schorl-native --ctl recenter` — 全パネルの相対立体配置を保ったまま目の前正面へ即時リセンター
  - `target/release/schorl-native --ctl output DP-1`（または `HDMI-A-1`） — メインミラー対象 Hyprland モニタを即時切替
  - `target/release/schorl-native --ctl size 2.5 1.45` — メインパネル幅(m)とコックピット距離(m)を即時変更
  - `target/release/schorl-native --ctl max-size 2560x1440`（または `native`） — メイン配信解像度上限の即時切替
  - `target/release/schorl-native --ctl preset cockpit-right|cockpit-left|dual-side|single` — 立体配置プリセット切替
  - `target/release/schorl-native --ctl panel-size <PANEL> <W>` / `panel-offset <PANEL> <DX> <DY> <DZ>|reset` / `panel-angle <PANEL> <YAW> <PITCH>` / `panel-max-size <PANEL> <WxH|auto>` — 個別パネル調整
  - `target/release/schorl-native --ctl resolution-mode balanced|main-priority` — 4K アトラス解像度配分切替
  - `target/release/schorl-native --ctl add-panel <OUTPUT[:ROLE][:WxH]>` / `remove-panel <PANEL>` — 実行中の仮想モニタ動的追加・削除
  - `target/release/schorl-native --ctl status` — 全パネル一覧・アトラス領域・エンコーダ・FPS・接続状態を表示
- **マルチ仮想モニタ立体コックピット（正面 2K ＋ 片側 YouTube ＋ 下段ターミナル）**:
  - 通常起動（物理 `HDMI-A-1` を残しつつ仮想モニタ追加）:
    ```bash
    scripts/schorl-cockpit.sh up --side right
    ```
  - 省 GPU / 2K 仮想メインモード（Quest オン中は物理 `HDMI-A-1` のみ非表示にして 2K `SCHORL-MAIN` へ集約、オフ・切断・クラッシュ時に 4K `HDMI-A-1` へ自動復帰。`DP-1` プロジェクター接続時は既定で `DP-1` を右パネルに統一ミラーし、`DP-*` には一切触れず保護）:
    ```bash
    scripts/schorl-cockpit.sh up --hide-physical --side right
    ```
  - 右パネルを任意の出力で明示上書きする場合（`--side-output auto|virtual|<NAME>`）:
    ```bash
    scripts/schorl-cockpit.sh up --side-output DP-2 --side right
    ```
  - 元へ戻す（1 コマンド復帰）:
    ```bash
    scripts/schorl-cockpit.sh down
    ```
- **USB ↔ Wi-Fi シームレス接続**:
  - ホストが `--bind 192.168.11.10:27189` + `--lan-interface enp4s0` で起動すると LAN UDP `27190` へ自動検出ビーコンを送出します (`0.0.0.0` は拒否・指定インタフェースの IPv4 とポートが必要)。LAN は TLS 1.3 の相互認証のみで、`SCHORL_TLS_CERT` / `SCHORL_TLS_KEY` / `SCHORL_TLS_CLIENT_CA` が要る。証明書の発行と手順は [quest-lan-pairing.md](quest-lan-pairing.md)。
  - Quest 3 アプリは起動時にまず `127.0.0.1:27189`（USB `adb reverse`）へ接続を試み、未接続なら保存済み LAN IP / UDP 自動検出へ自動フォールバックします（LAN から TCP `27189` への着信許可が必要）。
- 旧マルチウィンドウ nested compositor モードを使いたい場合は `SCHORL_MODE=compositor scripts/run-quest-native.sh` を指定します。

## 環境変数オプション

| 変数 | 既定値 | 内容 |
|---|---|---|
| `SCHORL_SHADER` | `shaders/default_world.frag` | 3D 世界シェーダー（`shaders/synth_sdf_world.frag` 等） |
| `SCHORL_ENCODER` | `auto` | `auto`（TouchDeck 稼働時は `x264` 自動選択）/ `x264` / `vaapi` |
| `SCHORL_ATLAS` | `3840x2160` | 2D アトラス解像度 |
| `SCHORL_WINDOW_SIZE` | `1600x1000` | 新規ウィンドウ初期画素サイズ（16:10） |
| `SCHORL_QP` | `16` | H.264 品質（低いほど高精細、`10..32`） |
| `SCHORL_RENDER_SCALE` | `1.25` | Quest 3 各眼スワップチェーン解像度倍率（`0.75..1.50`） |

## 操作（物理キーボード＆マウス）

`schorl-native` が開く入力窓にフォーカスしている間、すべてのキー（Ctrl/Alt/Esc/矢印・日本語 IME `ibus`）・マウス・スクロールがフォーカス中の VR ウィンドウへ直接届きます。

- **`F8` / `Shift+F8`**: フォーカス窓を次／前へ切替
- **`F9`**: フォーカス窓を目の前へ拡大ズーム（もう一度で元の位置・サイズへ復帰）
- **`F10`**: 全ウィンドウを現在の頭の正面アークへリセンター
- **`Ctrl+Alt+T`**: 新しい `foot` 端末を起動
- **`Ctrl+Alt+L`**: VR アプリランチャー（`schorl-launcher`）を起動
- **`Ctrl+Alt+B`**: 隔離プロファイルの Wayland Chromium を起動

## 操作（Quest コントローラ）

- **トリガー**: レーザー先のウィンドウをクリック＆フォーカス切替
- **A / X ボタン**: 右クリック
- **スティック上下（通常時）**: レーザー先のウィンドウをスクロール
- **グリップ（長押し）**: ウィンドウを 3D 空間で掴んで移動
  - ＋ **スティック上下**: 距離（手前／奥）の調整
  - ＋ **スティック左右**: ウィンドウ物理サイズの拡大・縮小
- **B / Y ボタン**: 全ウィンドウを現在の頭の位置・向きの正面アークへリセンター
- **自動消灯**: コントローラを机に置いて 2.5 秒静止するとレーザーとカーソル点が自動で消え、タイピング・物理マウス操作の邪魔になりません

## シェーダー ABI（Quest 3 から自動供給される Uniform）

| Uniform | 型 | 内容 |
|---|---|---|
| `v_ndc` | `in vec2` | ピクセルの NDC 座標 `[-1, +1]` |
| `u_invViewProj` | `mat4` | OpenXR `xrLocateViews` 非対称 FOV 対応の `inverse(proj * view)` |
| `u_eyePos` | `vec3` | ワールド空間での左右眼位置（STAGE 座標系） |
| `u_time` | `float` | 経過秒数 |
| `u_eye` | `int` | `0 = 左眼`, `1 = 右眼` |
| `u_resolution` | `vec2` | 各眼スワップチェーン解像度 |
| `u_windowCount` | `int` | 有効ウィンドウ数（最大 16） |
| `u_winInvModel[16]` | `mat4[]` | ワールド → 窓ローカル座標変換行列（窓は `z=0` 平面） |
| `u_winSize[16]` | `vec4[]` | `xy = 幅/高さ(m)`, `z = flags (bit0=focus, bit1=mapped, bit2=grab)`, `w = id` |
| `u_winUvRect[16]` | `vec4[]` | `u_atlas` 内の半テクセルインセット正規化 UV 矩形 `(u0, v0, u1, v1)` |
| `u_pointerOrigin` / `u_pointerDir` / `u_pointerActive` | `vec3` / `vec3` / `int` | Quest コントローラのレーザー光線（静止 2.5 秒で自動オフ） |
| `u_atlas` | `sampler2D` | ミップマップ＋16x 異方性フィルタ済み 2D ウィンドウアトラス |
