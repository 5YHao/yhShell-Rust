use argon2::{
    Argon2,
    password_hash::{
        Error as HashError, PasswordHash, PasswordHasher, PasswordVerifier, SaltString,
    },
};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const INVALID_RECORD: &str = "应用密码记录已损坏，无法解锁";
const RETRY_DELAY: Duration = Duration::from_secs(1);

pub struct AppPassword {
    path: PathBuf,
    unlocked: bool,
    retry_after: Option<Instant>,
}

impl AppPassword {
    pub fn new(directory: &Path) -> Self {
        Self {
            path: directory.join("app-password.phc"),
            unlocked: false,
            retry_after: None,
        }
    }

    fn read_record(&self) -> Result<Option<String>, String> {
        let record = match fs::read_to_string(&self.path) {
            Ok(record) => record,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("无法读取应用密码记录".into()),
        };
        let hash = PasswordHash::new(&record).map_err(|_| INVALID_RECORD)?;
        if hash.algorithm.as_str() != "argon2id" || hash.salt.is_none() || hash.hash.is_none() {
            return Err(INVALID_RECORD.into());
        }
        Ok(Some(record))
    }

    pub fn status(&self) -> Result<&'static str, String> {
        if self.unlocked {
            Ok("unlocked")
        } else if self.read_record()?.is_some() {
            Ok("locked")
        } else {
            Ok("setup")
        }
    }

    pub fn is_unlocked(&self) -> bool {
        self.unlocked
    }

    pub fn setup(&mut self, password: &str, confirmation: &str) -> Result<(), String> {
        if self.read_record()?.is_some() || self.unlocked {
            return Err("应用密码已设置，请重新打开应用后解锁".into());
        }
        if password.len() > 512 || password.chars().count() < 8 || password.trim().is_empty() {
            return Err("应用密码至少需要 8 个字符，且不能全为空白或超过 512 字节".into());
        }
        if password != confirmation {
            return Err("两次输入的密码不一致".into());
        }

        let salt = SaltString::encode_b64(uuid::Uuid::new_v4().as_bytes())
            .map_err(|_| "无法生成密码盐值")?;
        let hash = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|_| "无法生成应用密码验证值")?;
        let mut file =
            tempfile::NamedTempFile::new_in(self.path.parent().ok_or("无效的密码存储目录")?)
                .map_err(|_| "无法保存应用密码")?;
        file.write_all(hash.to_string().as_bytes())
            .and_then(|_| file.as_file().sync_all())
            .map_err(|_| "无法保存应用密码")?;
        file.persist_noclobber(&self.path).map_err(|err| {
            if err.error.kind() == io::ErrorKind::AlreadyExists {
                "应用密码已设置，请重新打开应用后解锁"
            } else {
                "无法保存应用密码"
            }
        })?;
        self.unlocked = true;
        Ok(())
    }

    pub fn unlock(&mut self, password: &str) -> Result<(), String> {
        if self.unlocked {
            return Ok(());
        }
        if self.retry_after.is_some_and(|until| Instant::now() < until) {
            return Err("请稍后再试".into());
        }
        let record = self.read_record()?.ok_or("请先设置应用密码")?;
        let hash = PasswordHash::new(&record).map_err(|_| INVALID_RECORD)?;
        match if password.len() <= 512 {
            Argon2::default().verify_password(password.as_bytes(), &hash)
        } else {
            Err(HashError::Password)
        } {
            Ok(()) => {
                self.unlocked = true;
                Ok(())
            }
            Err(HashError::Password) => {
                self.retry_after = Some(Instant::now() + RETRY_DELAY);
                Err("应用密码错误".into())
            }
            Err(_) => Err(INVALID_RECORD.into()),
        }
    }
}
