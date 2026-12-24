# Security Policy · 安全政策

## Reporting a Vulnerability · 回報漏洞

**Please do not open a public issue for security vulnerabilities.**
**請勿以公開 issue 回報安全漏洞。**

Instead, report privately via GitHub's **[Private vulnerability reporting](https://github.com/chococar-site/filetagsystem/security/advisories/new)**
(Security → Advisories → *Report a vulnerability*). We aim to acknowledge reports within a reasonable time and will coordinate a fix and disclosure with you.

請改用 GitHub 的**私密漏洞回報**(Security → Advisories → *Report a vulnerability*)。我們會在合理時間內回覆,並與您協調修復與揭露。

## Supported Versions · 支援版本

This project is in beta; only the latest `main` is supported.
本專案為 beta 階段,僅支援最新的 `main`。

## Secret Management · 密鑰管理

- The master key comes from the environment (`APP_MASTER_KEY`) or, if that is unset, from a generated 0600 key file **outside the data directory** (`APP_KEYFILE`) — never stored in the database or committed to the repository. Back the key file up separately.
  主金鑰由環境變數 `APP_MASTER_KEY` 提供;未設定時自動產生 0600 金鑰檔,放在**資料目錄之外**(`APP_KEYFILE`)。不入庫、不進 repo;金鑰檔請另外備份。
- Two-step verification secrets, the password of a PostgreSQL database chosen in the web UI and those of NAS accounts are encrypted with **AES-256-GCM**; passwords use bcrypt; backup codes are hashed.
  兩步驟驗證的密鑰、在網頁上選擇的 PostgreSQL 的密碼與 NAS 帳號的密碼以 **AES-256-GCM** 加密;密碼用 bcrypt;備用碼以 hash 儲存。
- OAuth client secrets and `DATABASE_URL` are only read from the environment and never stored by the server. They are in plain text in `.env`: let nobody else read it (`chmod 600 .env`).
  OAuth client secret 與 `DATABASE_URL` 只從環境變數讀取,伺服器不會另外儲存。它們在 `.env` 裡是明文,請不要讓其他人讀取(`chmod 600 .env`)。
- **Post-quantum**: data at rest and session tokens (HMAC-SHA256) use 256-bit symmetric keys; outgoing TLS (OAuth, PostgreSQL) is TLS 1.3 only and agrees on keys with X25519MLKEM768, or with X25519, which is not post-quantum, if the other side has no ML-KEM. A PostgreSQL server only uses X25519MLKEM768 with `ssl_groups = 'X25519MLKEM768:X25519'` (with OpenSSL 3.5 or later); by default it uses X25519. HTTPS to the browser depends on your reverse proxy, see the README. Certificates are still signed with ECDSA/RSA, as public authorities issue no others yet.
  **抗量子**:儲存的資料與登入憑證(HMAC-SHA256)使用 256 位元對稱金鑰;對外 TLS(OAuth、PostgreSQL)只用 TLS 1.3,以 X25519MLKEM768 協商金鑰;對方不支援 ML-KEM 時退回不抗量子的 X25519。PostgreSQL 伺服器要設 `ssl_groups = 'X25519MLKEM768:X25519'`(搭配 OpenSSL 3.5 以上)才會使用它,預設只用 X25519。瀏覽器端的 HTTPS 取決於您的反向代理(見 README)。憑證本身仍以 ECDSA/RSA 簽署,因為公開憑證機構尚未簽發其他種類。
- **Passkeys** are the one exception: the signature of a device is checked with ML-DSA if the device has it, else with Ed25519 or P-256. It only counts at the moment of signing in, so breaking a recording later gains nothing. Public keys of passkeys are stored as they are; they are no secrets.
  **Passkey** 是唯一的例外:裝置支援時以 ML-DSA 驗證簽章,否則用 Ed25519 或 P-256。簽章只在登入的當下有效,事後破解錄下的內容沒有用處。Passkey 的公開金鑰不是機密,直接儲存。
- `.env`, `*.db`, key files and local `config.toml` are git-ignored. Double-check before committing.
  `.env`、`*.db`、key 檔與本地 `config.toml` 均已被 git 忽略,提交前請再次確認。

## PostgreSQL

- With `DATABASE_URL`, the connection is encrypted and the certificate checked, unless the database is on the same machine or you add `sslmode=disable`. Without encryption, anybody on the way can read and change everything: only do that on a private network.
  使用 `DATABASE_URL` 時,連線會加密並驗證憑證,除非資料庫就在本機或加上 `sslmode=disable`。不加密時,途中的人能讀取並竄改所有內容,只能用在私有網路。
- Give the server an account that owns its own database and nothing else. The web UI makes one if you sign in as an administrator there; that password is used once and not stored.
  請給伺服器一個只擁有自己資料庫的帳號。在網頁上提供管理者帳號時,會自動建立這樣的帳號;管理者密碼只用一次,不會儲存。
- A new server can only be set up with the code it prints to its terminal or log.
  全新的伺服器只有輸入它印在終端機(或紀錄)的設定碼才能設定。

## Passkeys · Passkey 登入

- A passkey signs in without password and code, so adding one takes the current password, and a code if two-step verification is on. For ordinary users it is an extra way in: the password still works. `REQUIRE_ADMIN_2FA` therefore still asks for the authenticator app.
  Passkey 登入時不需要密碼與驗證碼,因此新增時要輸入目前的密碼(與兩步驟驗證碼)。對一般使用者,它是另外的登入方式,密碼照常可用,所以 `REQUIRE_ADMIN_2FA` 仍然要求驗證器 App。
- **System administrators can be limited to passkeys**: new installations are once the first one is made at an https address, others with a button under 管理 → 使用者. A password, GitHub or Google then no longer signs in an administrator who has a passkey, and admin rights only count in a session that has proven one. When such an administrator changes users, permissions, storages and the like, the passkey is asked for again if it was last proven more than 5 minutes ago; from then on a stolen session cookie is not enough for that. A stolen password gives neither the rights nor a new passkey: that takes a passkey of the account or a one-time code. Only a command on the server goes back (`recover-admin --password`), so whoever can run commands there, or write to the database, is still an administrator. `admin` on a single storage or folder is not covered. Make a second passkey on another device.
  **系統管理員可以限定只用 Passkey**:新安裝在 https 網址建立第一個之後就是如此,其他的在「管理 → 使用者」啟用。之後密碼、GitHub 與 Google 都不能登入有 Passkey 的系統管理員,管理權限也只在證明過 Passkey 的登入中有效。他們更改使用者、權限、儲存空間等重要操作時,若上次以 Passkey 證明已超過 5 分鐘,還要再確認一次,之後只偷到工作階段的 cookie 並不夠。偷到密碼既得不到權限,也無法新增 Passkey:那需要該帳號的 Passkey 或一次性代碼。只有在伺服器上執行指令才能改回來(`recover-admin --password`),因此能在那裡執行指令或寫入資料庫的人仍然等於管理員。只在某個儲存空間或資料夾有「管理員」權限的不包括在內。請在另一個裝置上再建立一個 Passkey。
- If somebody else had access to an account, have an administrator reset its password: that removes all of its passkeys and ends its sessions, and so do resetting two-step verification and `recover-admin`. Changing one's own password or signing out other devices does **not** remove passkeys. To get an account back by yourself, change the password **and** remove every passkey you do not know under 我的帳號 (My account); removing one also signs out all other devices. For an administrator account, look at the list again afterwards: until it was removed, that passkey could add more of them.
  帳號可能被他人使用過時,請管理員重設密碼:這會移除該帳號所有的 Passkey 並登出所有裝置;重設兩步驟驗證與 `recover-admin` 也會。自己變更密碼或登出其他裝置**不會**移除 Passkey。要自己收回帳號,請變更密碼,**並**到「我的帳號」移除不認得的 Passkey;移除時也會登出其他所有裝置。若是管理員帳號,移除後請再看一次清單:那個 Passkey 在移除之前可能又加了別的。
- `recover-admin` prints a **one-time code** if it is given the address of the site, or if administrators sign in only with a passkey. Whoever has it can take over that administrator account within 30 minutes, so do not leave it on a screen or in a log, and open the link only if the address is yours. It works once; the server keeps only its hash. Using it removes all other passkeys of the account and ends its sessions.
  An administrator can make such a code for another one under 管理 → 使用者 (Admin → Users), and has to confirm with a passkey of their own each time: give it only to somebody you see or whose voice you know. A code for oneself only adds a passkey. Signing out other devices or removing a passkey also ends the codes that account has made.
  `recover-admin` 加上網站的網址,或系統管理員只能用 Passkey 登入時,會印出**一次性代碼**。30 分鐘內拿到它的人就能接管那個管理員帳號,請不要留在螢幕或紀錄檔裡,並先確認網址是您的網站再開啟連結。它只能用一次,伺服器只保存雜湊;使用後,該帳號其他的 Passkey 全部移除,所有裝置都會登出。
  管理員也能在「管理 → 使用者」為另一位管理員發出代碼,每次都要用自己的 Passkey 確認:只在當面或以電話確認是本人時才交給他。為自己發出的代碼只新增 Passkey。登出其他裝置或移除 Passkey 時,該帳號發出的代碼也一併失效。

## Thumbnails and Video Conversion · 縮圖與影片轉檔

If ffmpeg is installed, the server runs it on the videos in your library: for thumbnails, for everybody who may read them, and to convert them, for people with the "影片轉檔" right. It is given the opened file (on Windows, its path), only plain container formats, no network protocols and none of our secrets, but it runs as the server's user and parses untrusted files: **keep ffmpeg up to date**. `TRANSCODE=off` only turns off the conversion; to do without ffmpeg altogether, set `FFMPEG` to a program that does not exist, or use the small Docker image. The Docker image contains Debian's ffmpeg and the libraries it needs: their security updates only reach you with a newer image, so pull (or rebuild) it regularly.

The first page of a PDF is drawn for its thumbnail, also for everybody who may read the file, and without ffmpeg: by a second process of the server itself, with limits on memory and time but the same user. No setting turns that off.

安裝了 ffmpeg 時,伺服器會以它處理檔案庫裡的影片:為所有能讀取的人產生縮圖,並為有「影片轉檔」權限的人轉檔。它只會拿到已開啟的檔案(Windows 上是路徑)、只接受一般容器格式、不能使用網路協定,也看不到我們的密鑰;但它以伺服器的身分執行並解析不可信的檔案,**請保持 ffmpeg 更新**。`TRANSCODE=off` 只關閉轉檔;完全不要使用 ffmpeg 時,把 `FFMPEG` 設成不存在的程式,或使用小的 Docker 映像。Docker 映像內含 Debian 的 ffmpeg 與它需要的函式庫,安全性更新只隨新的映像而來,請定期更新(或重新建置)映像。

PDF 的縮圖是它的第一頁,同樣為所有能讀取的人產生,不需要 ffmpeg:由伺服器自己的另一個程序來畫,有記憶體與時間上限,但以相同的使用者身分執行。沒有設定可以關閉。

## Scope Highlights · 設計中的防護重點

Path-traversal guards (a symlink inside a storage opens nothing that the rules for its target explicitly deny; where they say nothing, the rules for the link decide), JWT algorithm pinning + httpOnly/SameSite cookies + an Origin check against CSRF, OAuth `state`/PKCE/`email_verified` account linking, passkeys with user verification and single-use challenges, refresh-token rotation with replay detection, sandboxed/​CSP-isolated preview (untrusted text is rendered as plain text nodes, never HTML) + zip-slip/decompression-bomb limits, login rate-limiting/lockout, and an audit log. A NAS (SMB) is read with an account of its own, encrypted if it can (SMB 3) and otherwise signed; its address may be in a private network, but not this machine or a cloud metadata service. Symlinks that the NAS follows itself cannot all be recognised, so switch that off there (`follow symlinks = no` in Samba) if you deny access to some of its folders. See [`docs/design-v0.6.md`](docs/design-v0.6.md) §6–§9 for details.

路徑穿越防護(儲存空間內的符號連結不會打開其目標規則明確拒絕的內容;目標的規則沒有提到時,由連結所在位置的規則決定)、JWT 演算法鎖定 + httpOnly/SameSite cookie + 防 CSRF 的 Origin 檢查、OAuth `state`/PKCE/`email_verified` 帳號連結、要求驗證使用者且挑戰值只能用一次的 Passkey、refresh token 輪替與重放偵測、預覽內容沙箱化 + CSP(不可信文字一律以純文字節點呈現,不渲染 HTML)+ zip-slip/解壓炸彈上限、登入限流/鎖定、稽核紀錄。NAS(SMB)以專用帳號讀取,支援時加密(SMB 3),否則簽章;位址可以在私有網路,但不能是伺服器自己或雲端 metadata 服務。NAS 自己跟隨的符號連結無法全部辨識,若要拒絕存取其中某些資料夾,請在 NAS 關閉跟隨(Samba 的 `follow symlinks = no`)。詳見 [`docs/design-v0.6.md`](docs/design-v0.6.md) §6–§9。
