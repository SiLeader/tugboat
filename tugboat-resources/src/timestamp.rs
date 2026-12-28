// Copyright 2025- SiLeader (Cerussite).
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use jiff::Timestamp;
use jiff::tz::Offset;

/// Format a timestamp as RFC 3339 in UTC with a `+00:00` offset.
///
/// Fractional seconds use the shortest of 0, 3, 6 or 9 digits that loses no
/// precision. This is the format published in API objects and runtime responses.
pub fn to_rfc3339(timestamp: Timestamp) -> String {
    let nanos = timestamp.subsec_nanosecond();
    let precision = if nanos == 0 {
        0
    } else if nanos % 1_000_000 == 0 {
        3
    } else if nanos % 1_000 == 0 {
        6
    } else {
        9
    };
    format!("{:.precision$}", timestamp.display_with_offset(Offset::UTC))
}

#[cfg(test)]
mod tests {
    use super::to_rfc3339;
    use jiff::Timestamp;

    #[test]
    fn formats_with_utc_offset_and_grouped_precision() {
        for (nanos, expected) in [
            (0, "2023-03-15T16:00:00+00:00"),
            (120_000_000, "2023-03-15T16:00:00.120+00:00"),
            (123_450_000, "2023-03-15T16:00:00.123450+00:00"),
            (123_456_780, "2023-03-15T16:00:00.123456780+00:00"),
        ] {
            let timestamp = Timestamp::new(1_678_896_000, nanos).expect("timestamp");
            assert_eq!(to_rfc3339(timestamp), expected);
        }
    }
}
