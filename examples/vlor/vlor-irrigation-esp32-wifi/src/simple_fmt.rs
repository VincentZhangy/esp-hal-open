// simple_fmt.rs
#![no_std]

use core::fmt::Write;
use core::ptr;

/// 简单的格式化工具
pub struct BufferWriter<'a> {
    buffer: &'a mut [u8],
    position: usize,
}

impl<'a> BufferWriter<'a> {
    /// 创建新的写入器
    pub fn new(buffer: &'a mut [u8]) -> Self {
        Self {
            buffer,
            position: 0,
        }
    }

    /// 获取已写入的内容
    pub fn as_slice(&self) -> &[u8] {
        &self.buffer[..self.position]
    }

    /// 获取已写入的长度
    pub fn len(&self) -> usize {
        self.position
    }

    /// 是否为空
    pub fn is_empty(&self) -> bool {
        self.position == 0
    }

    /// 清空缓冲区
    pub fn clear(&mut self) {
        self.position = 0;
    }

    /// 获取当前位置
    pub fn position(&self) -> usize {
        self.position
    }
}

// 实现 Write trait
impl Write for BufferWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let remaining = self.buffer.len() - self.position;

        if bytes.len() > remaining {
            return Err(core::fmt::Error);
        }

        self.buffer[self.position..self.position + bytes.len()].copy_from_slice(bytes);
        self.position += bytes.len();
        Ok(())
    }
}

/// 格式化错误
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FmtError {
    BufferTooSmall,
}

/// 格式化到缓冲区 - 修复版本
pub fn format_to_buffer<'a>(buffer: &'a mut [u8], args: core::fmt::Arguments<'_>) -> Result<&'a [u8], FmtError> {
    let position = {
        // 创建一个可变的BufferWriter，这个可变借用只在当前块内有效
        let mut writer = BufferWriter::new(buffer);
        match write!(&mut writer, "{}", args) {
            Ok(_) => writer.position(),
            Err(_) => return Err(FmtError::BufferTooSmall),
        }
        // writer在块结束时被释放，对buffer的可变借用也随之结束
    };

    // 此时已经没有对buffer的可变引用了，可以安全地创建不可变引用
    Ok(&buffer[..position])
}

/// 预定义大小的静态格式化函数 - 修复版本
pub fn format_static_32(args: core::fmt::Arguments<'_>) -> Result<&'static [u8], FmtError> {
    static mut BUFFER: [u8; 32] = [0; 32];

    unsafe {
        // 方法1：使用addr_of_mut!获取原始指针，然后转换为切片引用
        let buffer_ptr = ptr::addr_of_mut!(BUFFER) as *mut u8;
        // 创建切片引用而不使用BUFFER变量本身
        let buffer = core::slice::from_raw_parts_mut(buffer_ptr, 32);

        let mut writer = BufferWriter::new(buffer);
        match write!(&mut writer, "{}", args) {
            Ok(_) => {
                let position = writer.position();
                // 将可变切片转换为不可变切片返回
                Ok(core::slice::from_raw_parts(buffer.as_ptr(), position))
            }
            Err(_) => Err(FmtError::BufferTooSmall),
        }
    }
}

pub fn format_static_64(args: core::fmt::Arguments<'_>) -> Result<&'static [u8], FmtError> {
    static mut BUFFER: [u8; 64] = [0; 64];

    unsafe {
        // 方法1：使用addr_of_mut!获取原始指针，然后转换为切片引用
        let buffer_ptr = ptr::addr_of_mut!(BUFFER) as *mut u8;
        // 创建切片引用而不使用BUFFER变量本身
        let buffer = core::slice::from_raw_parts_mut(buffer_ptr, 32);

        let mut writer = BufferWriter::new(buffer);
        match write!(&mut writer, "{}", args) {
            Ok(_) => {
                let position = writer.position();
                // 将可变切片转换为不可变切片返回
                Ok(core::slice::from_raw_parts(buffer.as_ptr(), position))
            }
            Err(_) => Err(FmtError::BufferTooSmall),
        }
    }
}

pub fn format_static_128(args: core::fmt::Arguments<'_>) -> Result<&'static [u8], FmtError> {
    static mut BUFFER: [u8; 128] = [0; 128];

    unsafe {
        // 方法1：使用addr_of_mut!获取原始指针，然后转换为切片引用
        let buffer_ptr = ptr::addr_of_mut!(BUFFER) as *mut u8;
        // 创建切片引用而不使用BUFFER变量本身
        let buffer = core::slice::from_raw_parts_mut(buffer_ptr, 32);

        let mut writer = BufferWriter::new(buffer);
        match write!(&mut writer, "{}", args) {
            Ok(_) => {
                let position = writer.position();
                // 将可变切片转换为不可变切片返回
                Ok(core::slice::from_raw_parts(buffer.as_ptr(), position))
            }
            Err(_) => Err(FmtError::BufferTooSmall),
        }
    }
}

/// 更简单的方案：直接使用 Write trait
pub fn format_direct<'a>(buffer: &'a mut [u8], args: core::fmt::Arguments<'_>) -> Result<&'a [u8], FmtError> {
    struct SimpleWriter<'a> {
        buffer: &'a mut [u8],
        pos: usize,
    }

    impl Write for SimpleWriter<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let bytes = s.as_bytes();
            let remaining = self.buffer.len() - self.pos;

            if bytes.len() > remaining {
                return Err(core::fmt::Error);
            }

            self.buffer[self.pos..self.pos + bytes.len()].copy_from_slice(bytes);
            self.pos += bytes.len();
            Ok(())
        }
    }

    // 将整个可变操作限制在一个块中
    let pos = {
        let mut writer = SimpleWriter { buffer, pos: 0 };
        match write!(&mut writer, "{}", args) {
            Ok(_) => writer.pos,
            Err(_) => return Err(FmtError::BufferTooSmall),
        }
    };

    // 此时SimpleWriter已经销毁，对buffer的可变借用结束
    Ok(&buffer[..pos])
}

/// 便捷宏：格式化到缓冲区
#[macro_export]
macro_rules! fmt_buf {
    ($buffer:expr, $($arg:tt)*) => {{
        $crate::simple_fmt::format_direct($buffer, format_args!($($arg)*))
    }};
}

/// 便捷宏：格式化到静态缓冲区
#[macro_export]
macro_rules! fmt_static {
    (32, $($arg:tt)*) => {{
        $crate::simple_fmt::format_static_32(format_args!($($arg)*))
    }};

    (64, $($arg:tt)*) => {{
        $crate::simple_fmt::format_static_64(format_args!($($arg)*))
    }};

    (128, $($arg:tt)*) => {{
        $crate::simple_fmt::format_static_128(format_args!($($arg)*))
    }};
}