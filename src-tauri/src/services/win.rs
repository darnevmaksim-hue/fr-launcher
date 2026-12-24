//! Windows: скрываем консольные окна у дочерних процессов.
//!
//! Лаунчер — GUI-приложение (windows subsystem), но `where`, `java.exe -version`,
//! инсталляторы Forge/NeoForge, `taskkill` и сама игра — консольные программы.
//! Без CREATE_NO_WINDOW Windows создаёт для каждого такого процесса видимое окно
//! терминала. Флаг скрывает консоль, не мешая GUI-окнам (окно Minecraft, прогресс
//! инсталлятора и т.д.) и работе stdout/stderr через пайпы.

use std::process::Command;

pub trait HideConsole {
    fn hide_console(&mut self) -> &mut Self;
}

impl HideConsole for Command {
    fn hide_console(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}
