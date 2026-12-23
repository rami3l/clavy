use std::fmt;

use clavy::error::Error;
use embed_plist::embed_info_plist;

use crate::cmd::clavy;

mod cmd;

mod _built {
    include!(concat!(env!("OUT_DIR"), "/built.rs"));
}

embed_info_plist!("../assets/Info.plist");

fn main() -> Result<(), MainError> {
    clavy().run().dispatch().map_err(MainError)
}

struct MainError(Error);

impl fmt::Debug for MainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.0)
    }
}
