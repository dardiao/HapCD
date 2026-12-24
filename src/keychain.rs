//! 钥匙串（0.13.0）：本地加密保险库 + expect 自动应答 + SSH 密钥生成。
//!
//! 设计参考 Navop 的 Keychain 页（凭据列表、密码/密钥/expect 三段表单、
//! 主密码解锁、密钥生成器），代码全新自写。本模块只做纯逻辑，不碰 GUI：
//!
//! - [`Credential`]：一条凭据。密码段（username/password）、密钥段
//!   （key_username/key_path/key_content/key_passphrase）、expect 段
//!   （提示正则 + 要发送的内容）三段共存于一条记录，`has_*` 判断哪段有效。
//! - [`Vault`]：保险库文件 `~/.hapcd/keychain.vault`。主密码经 Argon2id
//!   （m=64MiB、t=3、p=1，16 字节随机盐）派生 32 字节密钥，
//!   XChaCha20-Poly1305（每次保存换随机 24 字节 nonce）加密
//!   `{version, credentials}` JSON。文件本身是 JSON 头
//!   `{magic, version, kdf 参数, salt, nonce, ciphertext}`，二进制字段
//!   用手写 hex 编码，不为此多引 base64 依赖。写入走 tmp+rename 原子替换，
//!   Unix 下权限 0600。
//! - [`ExpectWatcher`]：喂终端输出文本，命中用户名提示后发送用户名并
//!   「武装」密码应答；密码提示只在武装窗口内（30 秒）才回答，单独出现的
//!   密码提示（如 sudo）永不自动填写。
//! - [`generate_keypair`]：用 ssh-key 生成 Ed25519 / ECDSA P-256 / P-384 /
//!   RSA 3072 密钥对，返回 OpenSSH 私钥文本与 authorized_keys 公钥行。
//!
//! 安全约定：派生密钥与明文 JSON 用 `Zeroizing` 包裹；`Credential` /
//! `Vault` / `ExpectWatcher` 的 `Debug` 手写脱敏，密码、私钥内容、
//! 口令、expect 发送内容永不进日志。

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use argon2::{Algorithm as ArgonAlgorithm, Argon2, Params, Version as ArgonVersion};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use regex::Regex;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

// ---------------------------------------------------------------------------
// Credential
// ---------------------------------------------------------------------------

/// 一条钥匙串凭据：密码段、密钥段、expect 段共存，空字段表示该段未填。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Credential {
    /// 唯一 id（`new()` 时随机生成；空 id 在 `Vault::upsert` 时补发）。
    pub id: String,
    /// 显示名（列表里看的名字）。
    pub name: String,
    /// 密码段：用户名。
    pub username: String,
    /// 密码段：密码。
    pub password: String,
    /// 是否允许同步（同步功能落地前只是标记，默认关）。
    pub allow_sync: bool,
    /// 密钥段：用密钥登录时的用户名（可与密码段不同）。
    pub key_username: String,
    /// 密钥段：私钥文件路径（与 key_content 二选一或都填，GUI 决定优先）。
    pub key_path: String,
    /// 密钥段：私钥内容（PEM/OpenSSH 文本）。
    pub key_content: String,
    /// 密钥段：私钥口令（passphrase）。
    pub key_passphrase: String,
    /// expect 段：用户名提示正则（空 = 用默认 `login|username:`）。
    pub expect_username: String,
    /// expect 段：命中用户名提示后发送的内容（空 = 发送 effective_username）。
    pub expect_username_send: String,
    /// expect 段：密码提示正则（空 = 用默认 `password:`）。
    pub expect_password: String,
    /// expect 段：命中密码提示后发送的内容（空 = 发送 password）。
    pub expect_password_send: String,
}

impl Default for Credential {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            username: String::new(),
            password: String::new(),
            allow_sync: false,
            key_username: String::new(),
            key_path: String::new(),
            key_content: String::new(),
            key_passphrase: String::new(),
            expect_username: String::new(),
            expect_username_send: String::new(),
            expect_password: String::new(),
            expect_password_send: String::new(),
        }
    }
}

impl Credential {
    /// 新凭据：分配随机 id，其余字段为空、allow_sync 关。
    pub fn new() -> Self {
        Self {
            id: random_id(),
            ..Self::default()
        }
    }

    /// 密码段是否填了密码。
    pub fn has_password(&self) -> bool {
        !self.password.is_empty()
    }

    /// 密钥段是否有私钥（内容或路径任一非空）。
    pub fn has_key(&self) -> bool {
        !self.key_content.trim().is_empty() || !self.key_path.trim().is_empty()
    }

    /// expect 段是否填了任何字段（GUI 据此决定要不要挂 ExpectWatcher）。
    pub fn has_expect(&self) -> bool {
        !self.expect_username.is_empty()
            || !self.expect_username_send.is_empty()
            || !self.expect_password.is_empty()
            || !self.expect_password_send.is_empty()
    }

    /// 连接时默认用的用户名：有密钥且填了密钥用户名时用它，
    /// 否则用密码段用户名，再否则回退密钥用户名。
    pub fn effective_username(&self) -> &str {
        if self.has_key() && !self.key_username.is_empty() {
            &self.key_username
        } else if !self.username.is_empty() {
            &self.username
        } else {
            &self.key_username
        }
    }

    /// 列表搜索：空查询全中；否则大小写不敏感子串匹配名称与两个用户名。
    pub fn search_matches(&self, q: &str) -> bool {
        let q = q.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        self.name.to_lowercase().contains(&q)
            || self.username.to_lowercase().contains(&q)
            || self.key_username.to_lowercase().contains(&q)
    }
}

impl fmt::Debug for Credential {
    /// 脱敏 Debug：只露 id/名称/用户名与各段有无，秘密字段永不输出。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("username", &self.username)
            .field("has_password", &self.has_password())
            .field("allow_sync", &self.allow_sync)
            .field("key_username", &self.key_username)
            .field("has_key", &self.has_key())
            .field("has_expect", &self.has_expect())
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Vault
// ---------------------------------------------------------------------------

/// 保险库错误。`WrongPassword` 与 `Corrupt` 可区分：文件结构坏了是
/// Corrupt；结构完好但 AEAD 解不开是 WrongPassword（密文被篡改也会
/// 落到 WrongPassword——AEAD 无法区分口令错与篡改，GUI 提示时一并说明）。
#[derive(Debug)]
pub enum VaultError {
    /// 保险库文件不存在（还没创建过）。
    NotInitialized,
    /// 主密码错误（或密文/盐/nonce 被篡改）。
    WrongPassword,
    /// 文件结构损坏（JSON 解析失败、magic/版本不对、参数越界等）。
    Corrupt(String),
    /// 读写文件失败，或前置条件不满足（已存在拒绝覆盖、主密码为空）。
    Io(String),
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VaultError::NotInitialized => write!(f, "钥匙串尚未创建"),
            VaultError::WrongPassword => write!(f, "主密码错误（或保险库文件已损坏）"),
            VaultError::Corrupt(msg) => write!(f, "保险库文件损坏：{msg}"),
            VaultError::Io(msg) => write!(f, "保险库读写失败：{msg}"),
        }
    }
}

impl std::error::Error for VaultError {}

/// 保险库文件路径：数据目录下的 `keychain.vault`。
pub fn vault_path() -> PathBuf {
    crate::yt::data_dir().join("keychain.vault")
}

/// 保险库是否已创建（GUI 据此在「创建主密码 / 输入主密码解锁」间二选一）。
pub fn vault_exists() -> bool {
    vault_path().exists()
}

const VAULT_MAGIC: &str = "hapcd-keychain";
const VAULT_VERSION: u32 = 1;
/// AEAD 附加数据：把密文绑到本格式，防跨格式搬运。
const VAULT_AAD: &[u8] = b"hapcd-keychain-v1";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;

/// Argon2id 参数（m 单位 KiB）。新建保险库用 DEFAULT；
/// 解锁时以文件头里存的参数为准，今后调强默认值不影响老库。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct KdfParams {
    m_cost: u32,
    t_cost: u32,
    p_cost: u32,
}

impl KdfParams {
    /// m=64MiB、t=3、p=1（强于 OWASP 最低推荐 m=19MiB、t=2、p=1）。
    const DEFAULT: Self = Self {
        m_cost: 64 * 1024,
        t_cost: 3,
        p_cost: 1,
    };

    /// 文件头参数的合理性闸门：被篡改成天文数字时拒绝派生，
    /// 防解锁时被拖进几 GiB 内存/无限循环。
    fn validate(&self) -> Result<(), VaultError> {
        if !(8..=1024 * 1024).contains(&self.m_cost)
            || !(1..=10).contains(&self.t_cost)
            || !(1..=16).contains(&self.p_cost)
        {
            return Err(VaultError::Corrupt(format!(
                "KDF 参数越界（m={} t={} p={}）",
                self.m_cost, self.t_cost, self.p_cost
            )));
        }
        Ok(())
    }
}

/// 保险库文件头（明文 JSON，二进制字段 hex 编码）。
#[derive(Serialize, Deserialize)]
struct VaultFile {
    magic: String,
    version: u32,
    kdf: KdfHeader,
    salt: String,
    nonce: String,
    ciphertext: String,
}

#[derive(Serialize, Deserialize)]
struct KdfHeader {
    algorithm: String,
    #[serde(flatten)]
    params: KdfParams,
}

/// 加密前的明文结构。
#[derive(Serialize, Deserialize)]
struct VaultPlain {
    version: u32,
    credentials: Vec<Credential>,
}

/// 已解锁的保险库：派生密钥只在内存（Zeroizing），
/// 每次增删改立即整库重新加密落盘（换新 nonce）。
pub struct Vault {
    path: PathBuf,
    key: Zeroizing<[u8; KEY_LEN]>,
    salt: [u8; SALT_LEN],
    kdf: KdfParams,
    credentials: Vec<Credential>,
}

impl fmt::Debug for Vault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vault")
            .field("path", &self.path)
            .field("credentials", &self.credentials.len())
            .finish_non_exhaustive()
    }
}

impl Vault {
    /// 首次创建保险库并写入空库。文件已存在时拒绝覆盖（防误清），
    /// 主密码不能为空。
    pub fn create(password: &str) -> Result<Vault, VaultError> {
        Self::create_at(&vault_path(), password, KdfParams::DEFAULT)
    }

    /// 用主密码解锁已有保险库。文件不存在 → NotInitialized；
    /// 结构坏 → Corrupt；AEAD 解不开 → WrongPassword。
    pub fn unlock(password: &str) -> Result<Vault, VaultError> {
        Self::unlock_at(&vault_path(), password)
    }

    pub fn credentials(&self) -> &[Credential] {
        &self.credentials
    }

    /// 新增或更新一条凭据（按 id 匹配；id 为空时补发随机 id），落盘后生效。
    /// 写盘失败时内存状态不变。
    pub fn upsert(&mut self, mut cred: Credential) -> Result<(), VaultError> {
        if cred.id.is_empty() {
            cred.id = random_id();
        }
        let mut next = self.credentials.clone();
        match next.iter_mut().find(|c| c.id == cred.id) {
            Some(slot) => *slot = cred,
            None => next.push(cred),
        }
        self.save(&next)?;
        self.credentials = next;
        Ok(())
    }

    /// 按 id 删除一条凭据；id 不存在视为成功（幂等，不写盘）。
    pub fn remove(&mut self, id: &str) -> Result<(), VaultError> {
        if !self.credentials.iter().any(|c| c.id == id) {
            return Ok(());
        }
        let next: Vec<Credential> = self
            .credentials
            .iter()
            .filter(|c| c.id != id)
            .cloned()
            .collect();
        self.save(&next)?;
        self.credentials = next;
        Ok(())
    }

    /// 改主密码：换新盐重新派生密钥并整库重加密。
    /// KDF 参数沿用建库时的（不自动升级，避免弱机器上改密后解锁变慢）。
    pub fn change_password(&mut self, new_password: &str) -> Result<(), VaultError> {
        if new_password.is_empty() {
            return Err(VaultError::Io("主密码不能为空".to_string()));
        }
        let mut salt = [0u8; SALT_LEN];
        fill_random(&mut salt)?;
        let key = derive_key(new_password, &salt, self.kdf)?;
        write_vault_file(&self.path, &key, &salt, self.kdf, &self.credentials)?;
        self.key = key;
        self.salt = salt;
        Ok(())
    }

    fn create_at(path: &Path, password: &str, kdf: KdfParams) -> Result<Vault, VaultError> {
        if password.is_empty() {
            return Err(VaultError::Io("主密码不能为空".to_string()));
        }
        if path.exists() {
            return Err(VaultError::Io(format!(
                "{} 已存在，拒绝覆盖（如需重建请先手动移走旧文件）",
                path.display()
            )));
        }
        let mut salt = [0u8; SALT_LEN];
        fill_random(&mut salt)?;
        let key = derive_key(password, &salt, kdf)?;
        let vault = Vault {
            path: path.to_path_buf(),
            key,
            salt,
            kdf,
            credentials: Vec::new(),
        };
        vault.save(&vault.credentials)?;
        Ok(vault)
    }

    fn unlock_at(path: &Path, password: &str) -> Result<Vault, VaultError> {
        let raw = match fs::read(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(VaultError::NotInitialized)
            }
            Err(e) => return Err(VaultError::Io(format!("读取 {}：{e}", path.display()))),
        };
        let file: VaultFile = serde_json::from_slice(&raw)
            .map_err(|e| VaultError::Corrupt(format!("文件头解析失败：{e}")))?;
        if file.magic != VAULT_MAGIC {
            return Err(VaultError::Corrupt("magic 不匹配，不是钥匙串保险库".into()));
        }
        if file.version != VAULT_VERSION {
            return Err(VaultError::Corrupt(format!(
                "不支持的保险库版本 {}（本程序支持 {VAULT_VERSION}）",
                file.version
            )));
        }
        if file.kdf.algorithm != "argon2id" {
            return Err(VaultError::Corrupt(format!(
                "不支持的 KDF 算法 {}",
                file.kdf.algorithm
            )));
        }
        file.kdf.params.validate()?;
        let salt = hex_decode(&file.salt)
            .filter(|b| b.len() == SALT_LEN)
            .ok_or_else(|| VaultError::Corrupt("salt 编码损坏".into()))?;
        let nonce: [u8; NONCE_LEN] = hex_decode(&file.nonce)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| VaultError::Corrupt("nonce 编码损坏".into()))?;
        let ciphertext = hex_decode(&file.ciphertext)
            .ok_or_else(|| VaultError::Corrupt("ciphertext 编码损坏".into()))?;

        let mut salt_arr = [0u8; SALT_LEN];
        salt_arr.copy_from_slice(&salt);
        let key = derive_key(password, &salt_arr, file.kdf.params)?;
        let cipher = XChaCha20Poly1305::new(&Key::from(*key));
        let plain = cipher
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &ciphertext,
                    aad: VAULT_AAD,
                },
            )
            .map_err(|_| VaultError::WrongPassword)?;
        let plain = Zeroizing::new(plain);
        let parsed: VaultPlain = serde_json::from_slice(&plain)
            .map_err(|e| VaultError::Corrupt(format!("明文解析失败：{e}")))?;
        if parsed.version != VAULT_VERSION {
            return Err(VaultError::Corrupt(format!(
                "不支持的明文版本 {}",
                parsed.version
            )));
        }
        Ok(Vault {
            path: path.to_path_buf(),
            key,
            salt: salt_arr,
            kdf: file.kdf.params,
            credentials: parsed.credentials,
        })
    }

    fn save(&self, credentials: &[Credential]) -> Result<(), VaultError> {
        write_vault_file(&self.path, &self.key, &self.salt, self.kdf, credentials)
    }
}

/// Argon2id 派生 32 字节密钥。
fn derive_key(
    password: &str,
    salt: &[u8; SALT_LEN],
    kdf: KdfParams,
) -> Result<Zeroizing<[u8; KEY_LEN]>, VaultError> {
    let params = Params::new(kdf.m_cost, kdf.t_cost, kdf.p_cost, Some(KEY_LEN))
        .map_err(|e| VaultError::Corrupt(format!("KDF 参数无效：{e}")))?;
    let argon = Argon2::new(ArgonAlgorithm::Argon2id, ArgonVersion::V0x13, params);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    argon
        .hash_password_into(password.as_bytes(), salt, &mut *key)
        .map_err(|e| VaultError::Corrupt(format!("密钥派生失败：{e}")))?;
    Ok(key)
}

/// 加密并原子落盘：tmp 文件（0600）写满 fsync 后 rename 覆盖，
/// 再 fsync 目录（Unix），断电不留半截库。
fn write_vault_file(
    path: &Path,
    key: &[u8; KEY_LEN],
    salt: &[u8; SALT_LEN],
    kdf: KdfParams,
    credentials: &[Credential],
) -> Result<(), VaultError> {
    let plain = Zeroizing::new(
        serde_json::to_vec(&VaultPlain {
            version: VAULT_VERSION,
            credentials: credentials.to_vec(),
        })
        .map_err(|e| VaultError::Io(format!("凭据序列化失败：{e}")))?,
    );
    let mut nonce = [0u8; NONCE_LEN];
    fill_random(&mut nonce)?;
    let cipher = XChaCha20Poly1305::new(&Key::from(*key));
    let ciphertext = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: &plain,
                aad: VAULT_AAD,
            },
        )
        .map_err(|_| VaultError::Io("加密失败".into()))?;
    let file = VaultFile {
        magic: VAULT_MAGIC.to_string(),
        version: VAULT_VERSION,
        kdf: KdfHeader {
            algorithm: "argon2id".to_string(),
            params: kdf,
        },
        salt: hex_encode(salt),
        nonce: hex_encode(&nonce),
        ciphertext: hex_encode(&ciphertext),
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|e| VaultError::Io(format!("文件头序列化失败：{e}")))?;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| VaultError::Io(format!("创建目录 {}：{e}", parent.display())))?;
        }
    }
    let tmp = path.with_extension("vault.tmp");
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .map_err(|e| VaultError::Io(format!("打开 {}：{e}", tmp.display())))?;
        // tmp 残留自旧版本时 mode 不生效，显式收紧一次。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        f.write_all(&bytes)
            .and_then(|()| f.sync_all())
            .map_err(|e| VaultError::Io(format!("写入 {}：{e}", tmp.display())))?;
    }
    fs::rename(&tmp, path)
        .map_err(|e| VaultError::Io(format!("替换 {}：{e}", path.display())))?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ExpectWatcher
// ---------------------------------------------------------------------------

/// 默认用户名提示：`login:` / `Username:` 等。
const DEFAULT_USERNAME_PATTERN: &str = r"(?i)(?:login|username)\s*:";
/// 默认密码提示：`password:`（含 `Password:`）。
const DEFAULT_PASSWORD_PATTERN: &str = r"(?i)password\s*:";
/// 武装窗口：回答用户名后，密码提示须在此时间内出现才自动填写。
const ARM_WINDOW: Duration = Duration::from_secs(30);
/// 同一用户名提示的冷却：未完成一对（用户名+密码）时，
/// 5 秒内重复出现的用户名提示不重复回答（防重绘/回显误触发）。
const USERNAME_COOLDOWN: Duration = Duration::from_secs(5);
/// 尾部缓冲上限（字节）：够跨 chunk 拼提示，又不无限涨。
const BUFFER_CAP: usize = 4096;

/// 校验凭据 expect 段的正则（表单保存前调用）。
/// 空模式合法（用默认）；非空模式编译不过返回中文错误说明。
pub fn validate_expect(cred: &Credential) -> Result<(), String> {
    if !cred.expect_username.is_empty() {
        Regex::new(&cred.expect_username)
            .map_err(|e| format!("用户名提示正则无效：{e}"))?;
    }
    if !cred.expect_password.is_empty() {
        Regex::new(&cred.expect_password)
            .map_err(|e| format!("密码提示正则无效：{e}"))?;
    }
    Ok(())
}

/// expect 自动应答状态机。GUI 把终端输出文本喂给 [`feed`](Self::feed)，
/// 返回的行逐行发送（不含换行，发送方补 `\n` 或 `\r`）。
///
/// 语义：
/// - 命中用户名提示 → 发送用户名（expect_username_send，空则
///   effective_username），并武装密码应答 30 秒；
/// - 武装期内命中密码提示 → 发送密码（expect_password_send，空则
///   password），解除武装；未武装时密码提示永不回答（sudo 不自动填）；
/// - 武装期内又出现用户名提示（登录失败重提示）→ 按新一轮处理，
///   但受 5 秒冷却约束；完成一对后冷却解除，git 反复提示可连续应答；
/// - 输入先剥 ANSI 转义，尾部缓冲跨 chunk 拼接被切开的提示。
pub struct ExpectWatcher {
    username_re: Regex,
    password_re: Regex,
    username_send: String,
    password_send: String,
    buffer: String,
    armed_until: Option<Instant>,
    last_username_at: Option<Instant>,
    /// 上一轮用户名应答后是否已完成密码应答（完成则冷却解除）。
    pair_completed: bool,
}

impl ExpectWatcher {
    /// 从凭据构建：expect 段全空或正则编译失败返回 None。
    /// 只填了一个模式时另一个用默认；只填发送内容时两个模式都用默认。
    pub fn new(cred: &Credential) -> Option<Self> {
        if !cred.has_expect() {
            return None;
        }
        let username_pat = if cred.expect_username.is_empty() {
            DEFAULT_USERNAME_PATTERN
        } else {
            &cred.expect_username
        };
        let password_pat = if cred.expect_password.is_empty() {
            DEFAULT_PASSWORD_PATTERN
        } else {
            &cred.expect_password
        };
        Some(Self {
            username_re: Regex::new(username_pat).ok()?,
            password_re: Regex::new(password_pat).ok()?,
            username_send: if cred.expect_username_send.is_empty() {
                cred.effective_username().to_string()
            } else {
                cred.expect_username_send.clone()
            },
            password_send: if cred.expect_password_send.is_empty() {
                cred.password.clone()
            } else {
                cred.expect_password_send.clone()
            },
            buffer: String::new(),
            armed_until: None,
            last_username_at: None,
            pair_completed: false,
        })
    }

    /// 喂一段终端输出，返回要发送的行（不含换行）。
    pub fn feed(&mut self, text: &str) -> Vec<String> {
        self.feed_at(text, Instant::now())
    }

    /// 带显式时钟的 feed（单测注入时间走冷却/过期分支）。
    fn feed_at(&mut self, text: &str, now: Instant) -> Vec<String> {
        self.buffer.push_str(&strip_ansi(text));
        trim_buffer_tail(&mut self.buffer);

        let mut out = Vec::new();
        // 一段文本里可能同时含用户名+密码提示（如粘贴回放），循环消化，
        // 上限防病态正则/文本把循环拖死。
        for _ in 0..4 {
            if let Some(until) = self.armed_until {
                if now > until {
                    self.armed_until = None;
                }
            }
            if self.armed_until.is_some() {
                if let Some(m) = self.password_re.find(&self.buffer) {
                    let end = m.end();
                    self.buffer.drain(..end);
                    self.armed_until = None;
                    self.pair_completed = true;
                    out.push(self.password_send.clone());
                    continue;
                }
                // 武装期内重现用户名提示 = 登录失败重提示，按新一轮回答
                // （冷却内则先等着：密码提示可能还在路上，不能吞掉缓冲）。
                if let Some(m) = self.username_re.find(&self.buffer) {
                    if self.username_cooling(now) {
                        break;
                    }
                    let end = m.end();
                    self.buffer.drain(..end);
                    self.answer_username(now, &mut out);
                    continue;
                }
                break;
            }
            // 未武装：只看用户名提示；单独的密码提示不回答，
            // 其文本留在缓冲里，等用户名提示命中时一并排掉。
            match self.username_re.find(&self.buffer) {
                Some(m) => {
                    let end = m.end();
                    self.buffer.drain(..end);
                    if self.username_cooling(now) {
                        // 冷却内重复提示：消费掉不回答，
                        // 防缓冲里的旧提示在冷却过后被误答。
                        break;
                    }
                    self.answer_username(now, &mut out);
                }
                None => break,
            }
        }
        out
    }

    fn username_cooling(&self, now: Instant) -> bool {
        match self.last_username_at {
            Some(t) => !self.pair_completed && now.duration_since(t) < USERNAME_COOLDOWN,
            None => false,
        }
    }

    fn answer_username(&mut self, now: Instant, out: &mut Vec<String>) {
        self.last_username_at = Some(now);
        self.pair_completed = false;
        self.armed_until = Some(now + ARM_WINDOW);
        out.push(self.username_send.clone());
    }
}

impl fmt::Debug for ExpectWatcher {
    /// 脱敏 Debug：发送内容含密码，不输出。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExpectWatcher")
            .field("armed", &self.armed_until.is_some())
            .finish_non_exhaustive()
    }
}

/// 剥 ANSI 转义（CSI/OSC/单字符转义）与除 \n、\t 外的控制字符，
/// 让提示正则面对干净文本。\r 一并去掉（重绘提示靠它回行首）。
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    // CSI：参数/中间字节直到 final byte 0x40..=0x7E。
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC：直到 BEL 或 ESC \。
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\x1b';
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// 缓冲只留尾部 BUFFER_CAP 字节（按字符边界切）。
fn trim_buffer_tail(buffer: &mut String) {
    if buffer.len() <= BUFFER_CAP {
        return;
    }
    let mut cut = buffer.len() - BUFFER_CAP;
    while !buffer.is_char_boundary(cut) {
        cut += 1;
    }
    buffer.drain(..cut);
}

// ---------------------------------------------------------------------------
// 密钥生成
// ---------------------------------------------------------------------------

/// 可生成的 SSH 密钥算法（GUI 下拉用 `ALL` + `Display`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAlgorithm {
    Ed25519,
    EcdsaP256,
    EcdsaP384,
    Rsa3072,
}

impl KeyAlgorithm {
    pub const ALL: [KeyAlgorithm; 4] = [
        KeyAlgorithm::Ed25519,
        KeyAlgorithm::EcdsaP256,
        KeyAlgorithm::EcdsaP384,
        KeyAlgorithm::Rsa3072,
    ];
}

impl fmt::Display for KeyAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            KeyAlgorithm::Ed25519 => "Ed25519（推荐）",
            KeyAlgorithm::EcdsaP256 => "ECDSA P-256",
            KeyAlgorithm::EcdsaP384 => "ECDSA P-384",
            KeyAlgorithm::Rsa3072 => "RSA 3072",
        };
        f.write_str(label)
    }
}

/// 生成密钥对，返回 (OpenSSH 私钥文本, authorized_keys 公钥行)。
/// 私钥不加密（口令由用户在表单里另设 key_passphrase 语义，GUI 决定）；
/// 注释固定 `hapcd`。RSA 3072 生成可能耗时数秒，GUI 应放后台任务。
pub fn generate_keypair(alg: KeyAlgorithm) -> Result<(String, String), String> {
    use ssh_key::rand_core::UnwrapErr;
    use ssh_key::{Algorithm, EcdsaCurve, LineEnding, PrivateKey};

    let mut rng = UnwrapErr(ssh_key::getrandom::SysRng);
    let mut key = match alg {
        KeyAlgorithm::Ed25519 => PrivateKey::random(&mut rng, Algorithm::Ed25519),
        KeyAlgorithm::EcdsaP256 => PrivateKey::random(
            &mut rng,
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
        ),
        KeyAlgorithm::EcdsaP384 => PrivateKey::random(
            &mut rng,
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP384,
            },
        ),
        // PrivateKey::random 对 RSA 固定生成 4096 位；3072 需自己组装。
        KeyAlgorithm::Rsa3072 => ssh_key::private::RsaKeypair::random(&mut rng, 3072)
            .and_then(|pair| PrivateKey::new(pair.into(), "hapcd")),
    }
    .map_err(|e| format!("生成 {} 密钥失败：{e}", alg))?;
    key.set_comment("hapcd");
    let private = key
        .to_openssh(LineEnding::LF)
        .map_err(|e| format!("私钥编码失败：{e}"))?;
    let public = key
        .public_key()
        .to_openssh()
        .map_err(|e| format!("公钥编码失败：{e}"))?;
    Ok((private.to_string(), public))
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

/// 系统随机源填充（经 ssh-key 的 getrandom 再导出，避免多引 rand 依赖）。
fn fill_random(buf: &mut [u8]) -> Result<(), VaultError> {
    ssh_key::getrandom::fill(buf)
        .map_err(|e| VaultError::Io(format!("系统随机源不可用：{e}")))
}

/// 随机凭据 id：16 字节 hex。随机源挂了时退化为时间戳+计数器，
/// id 只需唯一、不承担安全职责，不能因此让新建凭据失败。
fn random_id() -> String {
    let mut buf = [0u8; 16];
    if ssh_key::getrandom::fill(&mut buf).is_ok() {
        return hex_encode(&buf);
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{t:016x}{n:016x}")
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        out.push((val(pair[0])? << 4) | val(pair[1])?);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 测试用廉价 KDF 参数（生产参数另有专门测试覆盖一轮）。
    const CHEAP: KdfParams = KdfParams {
        m_cost: 1024,
        t_cost: 1,
        p_cost: 1,
    };

    struct TempVault {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempVault {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hapcd-keychain-test-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("keychain.vault");
            Self { dir, path }
        }
    }

    impl Drop for TempVault {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn sample_cred(name: &str) -> Credential {
        let mut c = Credential::new();
        c.name = name.to_string();
        c.username = "alice".into();
        c.password = "s3cret!".into();
        c.key_username = "alice-key".into();
        c.key_content = "-----BEGIN OPENSSH PRIVATE KEY-----\nfake\n-----END OPENSSH PRIVATE KEY-----\n".into();
        c.key_passphrase = "phrase".into();
        c.expect_username = r"(?i)login\s*:".into();
        c.expect_password = r"(?i)password\s*:".into();
        c
    }

    #[test]
    fn vault_roundtrip_crud_and_search() {
        let tmp = TempVault::new();
        let mut vault = Vault::create_at(&tmp.path, "master-pw", CHEAP).unwrap();
        assert!(vault.credentials().is_empty());

        let a = sample_cred("生产服务器");
        let a_id = a.id.clone();
        vault.upsert(a).unwrap();
        let mut b = Credential::new();
        b.name = "GitHub".into();
        b.username = "bob".into();
        let b_id = b.id.clone();
        vault.upsert(b).unwrap();
        // 更新同 id 不新增。
        let mut a2 = sample_cred("生产服务器改名");
        a2.id = a_id.clone();
        vault.upsert(a2).unwrap();
        assert_eq!(vault.credentials().len(), 2);

        // 重新解锁，字段完整往返。
        let mut reopened = Vault::unlock_at(&tmp.path, "master-pw").unwrap();
        assert_eq!(reopened.credentials().len(), 2);
        let got = &reopened.credentials()[0];
        assert_eq!(got.id, a_id);
        assert_eq!(got.name, "生产服务器改名");
        assert_eq!(got.password, "s3cret!");
        assert_eq!(got.key_passphrase, "phrase");
        assert!(got.key_content.contains("OPENSSH PRIVATE KEY"));
        assert!(got.has_password() && got.has_key() && got.has_expect());

        // 搜索：名称/用户名、大小写不敏感、空查询。
        assert!(got.search_matches("生产"));
        assert!(got.search_matches("ALICE"));
        assert!(got.search_matches("alice-key"));
        assert!(got.search_matches(""));
        assert!(!got.search_matches("不存在"));

        // 删除 + 幂等删除不存在的 id。
        reopened.remove(&b_id).unwrap();
        reopened.remove("no-such-id").unwrap();
        let again = Vault::unlock_at(&tmp.path, "master-pw").unwrap();
        assert_eq!(again.credentials().len(), 1);
        assert_eq!(again.credentials()[0].id, a_id);
    }

    #[test]
    fn vault_wrong_password_tamper_and_corrupt() {
        let tmp = TempVault::new();
        // 不存在 → NotInitialized；空主密码拒绝；重复创建拒绝覆盖。
        assert!(matches!(
            Vault::unlock_at(&tmp.path, "x"),
            Err(VaultError::NotInitialized)
        ));
        assert!(Vault::create_at(&tmp.path, "", CHEAP).is_err());
        let mut vault = Vault::create_at(&tmp.path, "right", CHEAP).unwrap();
        vault.upsert(sample_cred("a")).unwrap();
        assert!(Vault::create_at(&tmp.path, "right", CHEAP).is_err());

        // 错口令 → WrongPassword。
        assert!(matches!(
            Vault::unlock_at(&tmp.path, "wrong"),
            Err(VaultError::WrongPassword)
        ));

        // 篡改密文一个 hex 位 → AEAD 失败（WrongPassword）。
        let raw = fs::read_to_string(&tmp.path).unwrap();
        let mut file: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let ct = file["ciphertext"].as_str().unwrap().to_string();
        let mut chars: Vec<char> = ct.chars().collect();
        chars[0] = if chars[0] == '0' { '1' } else { '0' };
        file["ciphertext"] = serde_json::Value::String(chars.into_iter().collect());
        fs::write(&tmp.path, serde_json::to_vec(&file).unwrap()).unwrap();
        assert!(matches!(
            Vault::unlock_at(&tmp.path, "right"),
            Err(VaultError::WrongPassword)
        ));

        // 结构损坏 → Corrupt；KDF 参数被改成天文数字 → Corrupt（不派生）。
        fs::write(&tmp.path, b"not json").unwrap();
        assert!(matches!(
            Vault::unlock_at(&tmp.path, "right"),
            Err(VaultError::Corrupt(_))
        ));
        let mut file: serde_json::Value = serde_json::from_str(&raw).unwrap();
        file["kdf"]["m_cost"] = serde_json::json!(u32::MAX);
        fs::write(&tmp.path, serde_json::to_vec(&file).unwrap()).unwrap();
        assert!(matches!(
            Vault::unlock_at(&tmp.path, "right"),
            Err(VaultError::Corrupt(_))
        ));
    }

    #[test]
    fn vault_change_password() {
        let tmp = TempVault::new();
        let mut vault = Vault::create_at(&tmp.path, "old-pw", CHEAP).unwrap();
        vault.upsert(sample_cred("a")).unwrap();
        assert!(vault.change_password("").is_err());
        vault.change_password("new-pw").unwrap();
        assert!(matches!(
            Vault::unlock_at(&tmp.path, "old-pw"),
            Err(VaultError::WrongPassword)
        ));
        let reopened = Vault::unlock_at(&tmp.path, "new-pw").unwrap();
        assert_eq!(reopened.credentials().len(), 1);
        assert_eq!(reopened.credentials()[0].password, "s3cret!");
    }

    #[test]
    fn vault_default_params_roundtrip() {
        // 生产参数（64MiB/t=3）真实跑一轮创建+解锁。
        assert_eq!(KdfParams::DEFAULT.m_cost, 64 * 1024);
        assert_eq!(KdfParams::DEFAULT.t_cost, 3);
        assert_eq!(KdfParams::DEFAULT.p_cost, 1);
        let tmp = TempVault::new();
        let mut vault = Vault::create_at(&tmp.path, "pw", KdfParams::DEFAULT).unwrap();
        vault.upsert(sample_cred("a")).unwrap();
        let reopened = Vault::unlock_at(&tmp.path, "pw").unwrap();
        assert_eq!(reopened.credentials().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn vault_file_permissions_0600() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempVault::new();
        let _vault = Vault::create_at(&tmp.path, "pw", CHEAP).unwrap();
        let mode = fs::metadata(&tmp.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn credential_helpers_and_debug_redaction() {
        let mut c = Credential::new();
        assert!(!c.id.is_empty());
        assert!(!c.has_password() && !c.has_key() && !c.has_expect());
        assert_eq!(c.effective_username(), "");

        c.username = "alice".into();
        c.key_username = "alice-key".into();
        // 无密钥时用密码段用户名；有密钥时密钥用户名优先。
        assert_eq!(c.effective_username(), "alice");
        c.key_path = "~/.ssh/id_ed25519".into();
        assert!(c.has_key());
        assert_eq!(c.effective_username(), "alice-key");
        c.username = String::new();
        c.key_path = String::new();
        assert_eq!(c.effective_username(), "alice-key");

        let s = sample_cred("x");
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("s3cret!"), "Debug 泄漏密码：{dbg}");
        assert!(!dbg.contains("phrase"), "Debug 泄漏口令：{dbg}");
        assert!(!dbg.contains("OPENSSH"), "Debug 泄漏私钥：{dbg}");
    }

    fn expect_cred() -> Credential {
        let mut c = Credential::new();
        c.username = "alice".into();
        c.password = "s3cret!".into();
        c.expect_username = r"(?i)(?:login|username)\s*:".into();
        c.expect_password = r"(?i)password\s*:".into();
        c
    }

    #[test]
    fn expect_username_then_password_and_repeat() {
        let mut w = ExpectWatcher::new(&expect_cred()).unwrap();
        assert_eq!(w.feed("host login: "), vec!["alice"]);
        assert_eq!(w.feed("Password: "), vec!["s3cret!"]);
        // 一对完成后密码提示单独出现不再回答。
        assert!(w.feed("Password: ").is_empty());
        // git 式反复提示：新一轮用户名+密码立即再答（冷却已解除）。
        assert_eq!(w.feed("Username for 'https://x': "), Vec::<String>::new());
        assert_eq!(w.feed("login: "), vec!["alice"]);
        assert_eq!(w.feed("password: "), vec!["s3cret!"]);
    }

    #[test]
    fn expect_password_alone_never_answered() {
        let mut w = ExpectWatcher::new(&expect_cred()).unwrap();
        // sudo 式单独密码提示：永不自动填。
        assert!(w.feed("[sudo] password for alice: ").is_empty());
        assert!(w.feed("Password: ").is_empty());
        // 之后正常登录流程仍可走通（旧密码提示文本被排掉）。
        assert_eq!(w.feed("login: "), vec!["alice"]);
        assert_eq!(w.feed("Password: "), vec!["s3cret!"]);
    }

    #[test]
    fn expect_split_chunks_ansi_and_defaults() {
        // 只填发送内容：模式走默认；发送内容优先于用户名/密码字段。
        let mut c = Credential::new();
        c.username = "alice".into();
        c.password = "pw".into();
        c.expect_username_send = "alice@corp".into();
        let mut w = ExpectWatcher::new(&c).unwrap();
        // 提示被切成两段 + ANSI 颜色包裹。
        assert!(w.feed("\x1b[1muser").is_empty());
        assert_eq!(w.feed("name:\x1b[0m "), vec!["alice@corp"]);
        assert_eq!(w.feed("\x1b[31mPassword:\x1b[0m "), vec!["pw"]);

        // 用户名+密码提示在同一段文本里：两个都答。
        let mut w = ExpectWatcher::new(&expect_cred()).unwrap();
        assert_eq!(
            w.feed("login: alice\r\nPassword: "),
            vec!["alice", "s3cret!"]
        );
    }

    #[test]
    fn expect_cooldown_and_arm_expiry() {
        let t0 = Instant::now();
        let mut w = ExpectWatcher::new(&expect_cred()).unwrap();
        assert_eq!(w.feed_at("login: ", t0), vec!["alice"]);
        // 武装期内 1 秒后重现用户名提示：冷却内不重复答。
        assert!(w
            .feed_at("login: ", t0 + Duration::from_secs(1))
            .is_empty());
        // 密码提示照常答（缓冲里的旧用户名提示被排掉）。
        assert_eq!(
            w.feed_at("Password: ", t0 + Duration::from_secs(2)),
            vec!["s3cret!"]
        );
        // 一对完成，3 秒时新用户名提示立即答。
        assert_eq!(
            w.feed_at("login: ", t0 + Duration::from_secs(3)),
            vec!["alice"]
        );
        // 武装过期（31 秒后）密码提示不再答。
        assert!(w
            .feed_at("Password: ", t0 + Duration::from_secs(34))
            .is_empty());
        // 未完成一对时，冷却过后（>5 秒）重现的用户名提示可再答。
        let mut w = ExpectWatcher::new(&expect_cred()).unwrap();
        assert_eq!(w.feed_at("login: ", t0), vec!["alice"]);
        assert_eq!(
            w.feed_at("login: ", t0 + Duration::from_secs(6)),
            vec!["alice"]
        );
    }

    #[test]
    fn expect_validation_and_none_cases() {
        // expect 全空 → 无 watcher，校验通过。
        let plain = Credential::new();
        assert!(ExpectWatcher::new(&plain).is_none());
        assert!(validate_expect(&plain).is_ok());

        // 坏正则 → watcher 为 None，校验报错且指明字段。
        let mut bad = expect_cred();
        bad.expect_username = "(".into();
        assert!(ExpectWatcher::new(&bad).is_none());
        let err = validate_expect(&bad).unwrap_err();
        assert!(err.contains("用户名"), "{err}");
        let mut bad2 = expect_cred();
        bad2.expect_password = "[z-a]".into();
        assert!(validate_expect(&bad2).unwrap_err().contains("密码"));

        assert!(validate_expect(&expect_cred()).is_ok());
    }

    #[test]
    fn keygen_ed25519_parseable() {
        let (private, public) = generate_keypair(KeyAlgorithm::Ed25519).unwrap();
        assert!(private.contains("BEGIN OPENSSH PRIVATE KEY"));
        assert!(public.starts_with("ssh-ed25519 "), "{public}");
        assert!(public.ends_with(" hapcd"), "{public}");
        let parsed = ssh_key::PrivateKey::from_openssh(&private).unwrap();
        assert_eq!(parsed.public_key().to_openssh().unwrap(), public);
    }

    #[test]
    fn keygen_ecdsa_parseable() {
        for (alg, prefix) in [
            (KeyAlgorithm::EcdsaP256, "ecdsa-sha2-nistp256 "),
            (KeyAlgorithm::EcdsaP384, "ecdsa-sha2-nistp384 "),
        ] {
            let (private, public) = generate_keypair(alg).unwrap();
            assert!(public.starts_with(prefix), "{alg}: {public}");
            let parsed = ssh_key::PrivateKey::from_openssh(&private).unwrap();
            assert_eq!(parsed.public_key().to_openssh().unwrap(), public);
        }
        // Display 标签与 ALL 顺序（GUI 下拉）。
        let labels: Vec<String> = KeyAlgorithm::ALL.iter().map(|a| a.to_string()).collect();
        assert_eq!(
            labels,
            vec!["Ed25519（推荐）", "ECDSA P-256", "ECDSA P-384", "RSA 3072"]
        );
    }

    #[test]
    fn keygen_rsa3072_parseable() {
        // debug 构建约 2 秒，release 更快，常驻套件。key_size 断言防
        // 误用 PrivateKey::random 的 RSA 4096 默认值。
        let (private, public) = generate_keypair(KeyAlgorithm::Rsa3072).unwrap();
        assert!(public.starts_with("ssh-rsa "), "{public}");
        let parsed = ssh_key::PrivateKey::from_openssh(&private).unwrap();
        assert_eq!(parsed.public_key().to_openssh().unwrap(), public);
        match parsed.key_data() {
            ssh_key::private::KeypairData::Rsa(pair) => assert_eq!(pair.key_size(), 3072),
            other => panic!("不是 RSA 密钥：{:?}", other.algorithm()),
        }
    }
}
