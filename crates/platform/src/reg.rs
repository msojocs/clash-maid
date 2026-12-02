//! 注册表读写的小封装：只写 HKCU，值只有字符串和二进制两种

use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_BINARY, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn check(code: WIN32_ERROR) -> io::Result<()> {
    if code == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
}

pub(crate) struct Key(HKEY);

// SAFETY: 注册表句柄可以在线程间使用
unsafe impl Send for Key {}

impl Key {
    /// 打开 `HKCU\<path>`，不存在时返回 None
    pub fn open(path: &str, write: bool) -> io::Result<Option<Self>> {
        Self::open_in(HKEY_CURRENT_USER, path, if write { KEY_READ | KEY_WRITE } else { KEY_READ })
    }

    /// 只读打开 `HKCR\<path>`：HKCU 与 HKLM 的类注册合并后的视图
    pub fn open_classes(path: &str) -> io::Result<Option<Self>> {
        Self::open_in(HKEY_CLASSES_ROOT, path, KEY_READ)
    }

    /// 只读打开 `HKLM\<path>`
    pub fn open_machine(path: &str) -> io::Result<Option<Self>> {
        Self::open_in(HKEY_LOCAL_MACHINE, path, KEY_READ)
    }

    fn open_in(root: HKEY, path: &str, access: REG_SAM_FLAGS) -> io::Result<Option<Self>> {
        let mut key = ptr::null_mut();
        // SAFETY: 路径以 0 结尾，key 是有效的输出指针
        match unsafe { RegOpenKeyExW(root, wide(path).as_ptr(), 0, access, &mut key) } {
            ERROR_FILE_NOT_FOUND => Ok(None),
            code => check(code).map(|()| Some(Self(key))),
        }
    }

    /// 打开 `HKCU\<path>`，不存在时创建（包括中间的键）
    pub fn create(path: &str) -> io::Result<Self> {
        let mut key = ptr::null_mut();
        // SAFETY: 路径以 0 结尾，其余参数为空或有效的输出指针
        check(unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide(path).as_ptr(),
                0,
                ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                ptr::null(),
                &mut key,
                ptr::null_mut(),
            )
        })?;
        Ok(Self(key))
    }

    /// 读取原始数据和类型，值不存在时返回 None。`name` 为空表示默认值。
    fn raw(&self, name: &str) -> io::Result<Option<(REG_VALUE_TYPE, Vec<u8>)>> {
        let name = wide(name);
        let mut kind = 0;
        let mut len = 0u32;
        // SAFETY: 只取长度
        match unsafe { RegQueryValueExW(self.0, name.as_ptr(), ptr::null(), &mut kind, ptr::null_mut(), &mut len) } {
            ERROR_FILE_NOT_FOUND => return Ok(None),
            code => check(code)?,
        }
        let mut data = vec![0u8; len as usize];
        // SAFETY: data 有 len 字节
        check(unsafe { RegQueryValueExW(self.0, name.as_ptr(), ptr::null(), &mut kind, data.as_mut_ptr(), &mut len) })?;
        data.truncate(len as usize);
        Ok(Some((kind, data)))
    }

    pub fn get_string(&self, name: &str) -> io::Result<Option<String>> {
        let Some((kind, data)) = self.raw(name)? else { return Ok(None) };
        if kind != REG_SZ && kind != REG_EXPAND_SZ {
            return Ok(None);
        }
        let units: Vec<u16> = data.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        Ok(Some(String::from_utf16_lossy(&units[..end])))
    }

    pub fn get_binary(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self.raw(name)?.filter(|(kind, _)| *kind == REG_BINARY).map(|(_, data)| data))
    }

    pub fn set_string(&self, name: &str, value: &str) -> io::Result<()> {
        let data = wide(value);
        // SAFETY: data 以 0 结尾，长度按字节计算
        check(unsafe {
            RegSetValueExW(self.0, wide(name).as_ptr(), 0, REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32)
        })
    }

    /// 删除一个值，不存在时也算成功
    pub fn delete_value(&self, name: &str) -> io::Result<()> {
        // SAFETY: 名称以 0 结尾
        match unsafe { RegDeleteValueW(self.0, wide(name).as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            code => check(code),
        }
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: 句柄由 RegOpenKeyExW / RegCreateKeyExW 返回，只关闭一次
        unsafe { RegCloseKey(self.0) };
    }
}

/// 删除 `HKCU\<path>` 及其所有子键，不存在时也算成功
pub(crate) fn delete_tree(path: &str) -> io::Result<()> {
    // SAFETY: 路径以 0 结尾
    match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(path).as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        code => check(code),
    }
}
