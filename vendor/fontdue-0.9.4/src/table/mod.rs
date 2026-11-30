mod gsub;
mod kern;
pub mod parse;

// fork: 不再使用（字形按需解析，不预载 gsub 字形）。
// pub use self::gsub::load_gsub;
pub use self::kern::*;
