// Keep private option records packed without requiring a proc-macro toolchain.
macro_rules! packed_flags {
    ($name:ident, $word:ty, $default:expr, $($get:ident $set:ident $bit:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        struct $name($word);
        impl Default for $name {
            fn default() -> Self { Self($default) }
        }
        impl $name {
            $(
                const fn $get(self) -> bool { self.0 & (1 << $bit) != 0 }
                const fn $set(&mut self, value: bool) {
                    self.0 = (self.0 & !(1 << $bit)) | ((value as $word) << $bit);
                }
            )+
        }
    };
}
