//! Small connectivity probe used only after a transport failure.
//!
//! Any HTTP response proves the path is back; authentication and status codes are deliberately
//! irrelevant here. The normal provider request remains the source of truth once online.

use std::time::Duration;

pub fn is_online() -> bool {
    let Ok(client) = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return false;
    };
    [
        "https://www.google.com/generate_204",
        "https://caldav.icloud.com/",
    ]
    .iter()
    .any(|url| client.get(*url).send().is_ok())
}
