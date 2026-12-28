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

pub mod v1 {
    include!(concat!(env!("OUT_DIR"), "/tugboat.meta.v1.rs"));

    impl crate::Resource for CustomResourceObject {
        fn type_meta() -> TypeMeta {
            TypeMeta {
                api_version: Some("meta/v1".to_string()),
                kind: Some("CustomResourceObject".to_string()),
            }
        }
    }

    impl crate::ObjectMetaResource for CustomResourceObject {
        fn object_meta(&self) -> &Option<ObjectMeta> {
            &self.object_meta
        }

        fn object_meta_mut(&mut self) -> &mut Option<ObjectMeta> {
            &mut self.object_meta
        }
    }

    impl crate::SetTypeMeta for CustomResourceObject {
        fn set_type_meta(&mut self, type_meta: TypeMeta) {
            self.type_meta = Some(type_meta);
        }
    }

    impl Time {
        pub fn now() -> Self {
            let now = std::time::SystemTime::now();
            let duration = now
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();

            let seconds = duration.as_secs() as i64;
            let nanos = duration.subsec_nanos() as i32;
            Time { seconds, nanos }
        }
    }

    impl serde::Serialize for Time {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            use serde::ser::Error;

            if !(0..1_000_000_000).contains(&self.nanos) {
                return Err(S::Error::custom("invalid timestamp"));
            }
            let timestamp = ::jiff::Timestamp::new(self.seconds, self.nanos)
                .map_err(|_| S::Error::custom("invalid timestamp"))?;
            serializer.serialize_str(&crate::timestamp::to_rfc3339(timestamp))
        }
    }

    impl<'de> serde::Deserialize<'de> for Time {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let s = String::deserialize(deserializer)?;
            let timestamp: ::jiff::Timestamp = s.parse().map_err(serde::de::Error::custom)?;
            // Protobuf timestamps count nanos forward from the second, even before the epoch.
            let mut seconds = timestamp.as_second();
            let mut nanos = timestamp.subsec_nanosecond();
            if nanos < 0 {
                seconds -= 1;
                nanos += 1_000_000_000;
            }
            Ok(Time { seconds, nanos })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn test_time_serialization() {
            let t = Time {
                seconds: 1678896000, // 2023-03-15T16:00:00Z
                nanos: 0,
            };
            let json = serde_json::to_string(&t).unwrap();
            assert_eq!(json, "\"2023-03-15T16:00:00+00:00\"");

            let t2: Time = serde_json::from_str(&json).unwrap();
            assert_eq!(t.seconds, t2.seconds);
            assert_eq!(t.nanos, t2.nanos);
        }

        #[test]
        fn test_time_deserialization() {
            let json = "\"2023-03-15T16:00:00.123456Z\"";
            let t: Time = serde_json::from_str(json).unwrap();
            assert_eq!(t.seconds, 1678896000);
            assert_eq!(t.nanos, 123456000);
        }

        #[test]
        fn test_time_with_offset_and_before_epoch() {
            let t: Time = serde_json::from_str("\"2023-03-16T01:00:00+09:00\"").unwrap();
            assert_eq!((t.seconds, t.nanos), (1678896000, 0));

            let t: Time = serde_json::from_str("\"1969-12-31T23:59:59.5Z\"").unwrap();
            assert_eq!((t.seconds, t.nanos), (-1, 500_000_000));
            assert_eq!(
                serde_json::to_string(&t).unwrap(),
                "\"1969-12-31T23:59:59.500+00:00\""
            );
        }

        #[test]
        fn test_time_rejects_invalid_values() {
            assert!(serde_json::from_str::<Time>("\"2023-03-15T16:00:00\"").is_err());
            assert!(
                serde_json::to_string(&Time {
                    seconds: 0,
                    nanos: -1
                })
                .is_err()
            );
        }
    }
}
