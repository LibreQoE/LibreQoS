use crate::console::success;
use crate::support_info::SupportInfo;
use std::path::Path;

#[derive(Default)]
pub struct LqosConfig {
    output: String,
}

impl SupportInfo for LqosConfig {
    fn get_string(&self) -> String {
        self.output.to_string()
    }

    fn get_name(&self) -> String {
        "LibreQoS Config File".to_string()
    }

    fn get_filename(&self) -> Option<String> {
        Some(lqos_config::config_path())
    }

    fn gather(&mut self) -> anyhow::Result<()> {
        let config_path = lqos_config::config_path();
        let path = Path::new(&config_path);
        if !path.exists() {
            anyhow::bail!("{config_path} could not be opened");
        }
        self.output = std::fs::read_to_string(path)?;
        success(&format!("Gathered {config_path}"));
        Ok(())
    }
}

impl LqosConfig {
    pub fn boxed() -> Box<Self> {
        Box::new(Self::default())
    }
}
