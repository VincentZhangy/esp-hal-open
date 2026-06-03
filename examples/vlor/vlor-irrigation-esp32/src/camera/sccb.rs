//! SCCB 包装器 - 适配 OV 系列摄像头（官方示例代码）
//!
//! OV 系列摄像头使用类 I2C 协议，但有细微差异

use esp_hal::i2c::master::{Error as I2cError, I2c};

/// SCCB 包装器，提供摄像头专用寄存器操作
pub struct Sccb<'d> {
    pub(crate) i2c: I2c<'d, esp_hal::Blocking>,
}

impl<'d> Sccb<'d> {
    /// 创建新的 SCCB 实例
    pub fn new(i2c: I2c<'d, esp_hal::Blocking>) -> Self {
        Self { i2c }
    }

    /// 探测设备地址（写入空数据测试响应）
    pub fn probe(&mut self, address: u8) -> Result<(), I2cError> {
        self.i2c.write(address, &[])
    }

    /// 读取单个寄存器
    pub fn read(&mut self, address: u8, reg: u8) -> Result<u8, I2cError> {
        // SCCB: 先写寄存器地址，再读数据
        self.i2c.write(address, &[reg])?;
        let mut buf = [0u8; 1];
        self.i2c.read(address, &mut buf)?;
        Ok(buf[0])
    }

    /// 写入单个寄存器
    pub fn write(&mut self, address: u8, reg: u8, value: u8) -> Result<(), I2cError> {
        self.i2c.write(address, &[reg, value])
    }
    
    /// 写入单个寄存器并强制读回验证（调试用）
    /// 
    /// ⚠️ 注意：某些 OV2640 寄存器（如 0xD3）写入后需要延时才能稳定
    /// 如果验证失败，请使用普通 write() + Timer::delay() + read() 的组合
    #[allow(dead_code)]
    pub fn write_verified(&mut self, address: u8, reg: u8, value: u8) -> Result<(), I2cError> {
        self.i2c.write(address, &[reg, value])?;
        let readback = self.read(address, reg)?;
        if readback != value {
            log::error!(
                "SCCB VERIFY FAILED: reg=0x{:02X}, wrote=0x{:02X}, read=0x{:02X}",
                reg, value, readback
            );
            return Err(I2cError::FifoExceeded);
        }
        Ok(())
    }

    /// 批量写入寄存器（带可选延时）
    pub fn write_regs(
        &mut self,
        address: u8,
        regs: &[(u8, u8)],
        delay: Option<&mut esp_hal::delay::Delay>,
    ) -> Result<(), I2cError> {
        for (reg, value) in regs {
            self.write(address, *reg, *value)?;
            // 部分寄存器写入后需要延时
            if let Some(ref d) = delay {
                d.delay_micros(10);
            }
        }
        Ok(())
    }

    /// 读取传感器 PID (Product ID)
    pub fn read_pid(&mut self, address: u8, pid_reg: u8) -> Result<u8, I2cError> {
        self.read(address, pid_reg)
    }

    /// 切换寄存器页（OV 传感器特性）
    pub fn set_bank(&mut self, address: u8, bank: u8) -> Result<(), I2cError> {
        // 0xFF 寄存器用于切换银行
        self.write(address, 0xFF, bank)
    }
    
    pub fn set_bank_with_delay(&mut self, address: u8, bank: u8, delay: &esp_hal::delay::Delay) -> Result<(), I2cError> {
        self.set_bank(address, bank)?;
        delay.delay_millis(10);
        Ok(())
    }
}