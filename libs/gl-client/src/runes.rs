use runeauth::{Alternative, Check, Condition, ConditionChecker, Restriction, Rune, RuneError};
use std::fmt::Display;
use std::time::{SystemTime, UNIX_EPOCH};

const RUNE_AUTHCODE_LEN: usize = 32;

/// Represents an entity that can provide restrictions.
///
/// The `Restrictor` trait should be implemented by types that are able to
/// produce a list of `Restriction`s. The `generate` method returns a `Result`
/// containing a vector of `Restriction`s or a `RuneError` in case of any error.
pub trait Restrictor {
    /// Retrieves the restrictions associated with the current instance.
    ///
    /// # Returns
    /// A `Result` containing a `Vec` of `Restriction`s. In the event of
    /// failure, returns a `RuneError`.
    fn generate(self) -> Result<Vec<Restriction>, RuneError>;
}

/// A factory responsible for carving runes.
///
/// `RuneFactory` provides utility functions to manipulate and produce runes
/// with certain characteristics, such as additional restrictions.
pub struct RuneFactory;

impl RuneFactory {
    /// Combines an original `Rune` with a list of restricters,
    /// and produces a new rune in base64 format.
    ///
    /// # Parameters
    /// - `origin`: A reference to the original `Rune` that will serve as the
    /// base.
    /// - `append`: A `Vec` containing entities that implement the `Restrictor`
    /// trait.
    ///
    /// # Returns
    /// A `Result` containing a `String` representing the carved rune in base64 format.
    /// In the event of any failure during the carving process, returns a `RuneError`.
    pub fn carve<T: Restrictor + Copy>(origin: &Rune, append: &[T]) -> Result<String, RuneError> {
        let mut restrictions = Vec::new();
        for restrictor in append {
            for restriction in restrictor.generate()? {
                // Custom restrictors can bypass the text parser.
                validate_ascii(restriction.encode().as_bytes())?;
                restrictions.push(restriction);
            }
        }
        Self::apply_restrictions(origin.clone(), restrictions)
    }

    /// Applies restrictions that the caller has already validated as ASCII.
    pub(crate) fn apply_restrictions(
        mut rune: Rune,
        restrictions: Vec<Restriction>,
    ) -> Result<String, RuneError> {
        for restriction in restrictions {
            rune.add_restriction(restriction)?;
        }
        Ok(rune.to_base64())
    }
}

pub(crate) fn parse_restrictions(
    restrictions: Vec<Vec<&str>>,
) -> Result<Vec<Restriction>, RuneError> {
    restrictions
        .into_iter()
        .map(|alts| {
            let joined = alts.join("|");
            validate_ascii(joined.as_bytes())?;
            Restriction::try_from(joined.as_str())
        })
        .collect()
}

pub(crate) fn validate_rune_bytes(rune: &[u8]) -> Result<(), RuneError> {
    let restrictions = rune
        .get(RUNE_AUTHCODE_LEN..)
        .ok_or_else(|| RuneError::ValueError("rune is missing its 32-byte authcode".into()))?;
    validate_ascii(restrictions)
}

// runeauth uses byte offsets derived from character counts when parsing restrictions.
fn validate_ascii(value: &[u8]) -> Result<(), RuneError> {
    if !value.is_ascii() {
        return Err(RuneError::ValueError(
            "rune restrictions must be ASCII".into(),
        ));
    }
    Ok(())
}

/// Predefined rule sets to generate `Restriction`s from.
#[derive(Clone, Copy)]
pub enum DefRules<'a> {
    /// Represents a rule set where only read operations are allowed. This
    /// translates to a `Restriction` that is "method^Get|method^List".
    ReadOnly,
    /// Represents a rule set where only the `pay` method is allowed. This
    /// translates to a `Restriction` that is "method=pay".
    Pay,
    /// A special rule that adds the alternatives of the given `DefRules`
    /// in a disjunctive set. Example: Add(vec![ReadOnly, Pay]) translates
    /// to a `Restriction` that is "method^Get|method^List|method=pay".
    Add(&'a [DefRules<'a>]),
}

impl<'a> Restrictor for DefRules<'a> {
    /// Generate the actual `Restriction` entities based on the predefined rule
    /// sets.
    ///
    /// # Returns
    /// A `Result` containing a vector of `Restriction` entities or a `RuneError`
    /// if there's any error while generating the restrictions.
    fn generate(self) -> Result<Vec<Restriction>, RuneError> {
        match self {
            DefRules::ReadOnly => {
                let a: Vec<Restriction> = vec![Restriction::new(vec![
                    alternative("method", Condition::BeginsWith, "Get").unwrap(),
                    alternative("method", Condition::BeginsWith, "List").unwrap(),
                ])
                .unwrap()];
                Ok(a)
            }
            DefRules::Pay => {
                let a =
                    vec![Restriction::new(vec![
                        alternative("method", Condition::Equal, "pay").unwrap()
                    ])
                    .unwrap()];
                Ok(a)
            }
            DefRules::Add(rules) => {
                let alt_set =
                    rules
                        .into_iter()
                        .try_fold(Vec::new(), |mut acc: Vec<Alternative>, rule| {
                            let mut alts = rule
                                .generate()?
                                .into_iter()
                                .flat_map(|r| r.alternatives)
                                .collect();
                            acc.append(&mut alts);
                            Ok(acc)
                        })?;
                let a = vec![Restriction::new(alt_set)?];
                Ok(a)
            }
        }
    }
}

impl<'a> Display for DefRules<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DefRules::ReadOnly => write!(f, "readonly"),
            DefRules::Pay => write!(f, "pay"),
            DefRules::Add(rules) => {
                write!(
                    f,
                    "{}",
                    rules.into_iter().fold(String::new(), |acc, r| {
                        if acc.is_empty() {
                            format!("{}", r)
                        } else {
                            format!("{}|{}", acc, r)
                        }
                    })
                )
            }
        }
    }
}

/// Creates an `Alternative` based on the provided field, condition, and value.
///
/// This function is a shorthand for creating new `Alternative` entities
/// without having to manually wrap field and value into `String`.
///
/// # Parameters
/// - `field`: The field on which the alternative is based.
/// - `cond`: The condition to check against the field.
/// - `value`: The value to match with the condition against the field.
///
/// # Returns
///
/// A result containing the created `Alternative` or a `RuneError` if there's
/// any error in the creation.
fn alternative(field: &str, cond: Condition, value: &str) -> Result<Alternative, RuneError> {
    Alternative::new(field.to_string(), cond, value.to_string(), false)
}

/// A context struct that holds information relevant to check a command against
/// a rune.
#[derive(Clone)]
pub struct Context {
    // The rpc method associated with the request.
    pub method: String,
    // The public key associated with the request.
    pub pubkey: String,
    // The unique id.
    pub unique_id: String,
    // The timestamp associated with the request.
    pub time: SystemTime,
    // Todo (nepet): Add param field that uses enum or serde to store the params  of a call.
}

/// Implementation of the `Check` trait for the `Context` struct, allowing it to
/// perform checks on rune alternatives.
impl Check for Context {
    /// Performs a check on an alternative based on the context's fields.
    ///
    /// # Arguments
    ///
    /// * `alt` - The alternative to check against the context.
    ///
    /// # Returns
    ///
    /// * `Ok(())` if the check is successful, an `Err` containing a `RuneError` otherwise.
    fn check_alternative(&self, alt: &Alternative) -> anyhow::Result<(), RuneError> {
        let value = match alt.get_field().as_str() {
            "" => self.unique_id.clone(),
            "method" => self.method.clone(),
            "pubkey" => self.pubkey.clone(),
            "time" => self
                .time
                .duration_since(UNIX_EPOCH)
                .map_err(|e| {
                    RuneError::Unknown(format!("Can not extract seconds from timestamp {:?}", e))
                })?
                .as_secs()
                .to_string(),
            // An absent field is distinct from a field with an empty value.
            field => {
                return match alt.get_condition() {
                    Condition::Missing | Condition::Comment => Ok(()),
                    _ => Err(RuneError::InvalidField(field.to_owned())),
                }
            }
        };
        ConditionChecker { value }.check_alternative(alt)
    }
}

#[cfg(test)]
mod tests {
    use super::{Context, DefRules, RuneFactory};
    use base64::{engine::general_purpose, Engine as _};
    use runeauth::{Alternative, Condition, Restriction, Rune};
    use std::time::SystemTime;

    #[test]
    fn test_rune_bytes_validate_restrictions_after_the_binary_authcode() {
        use super::{validate_rune_bytes, RUNE_AUTHCODE_LEN};

        let mut rune = vec![0xff; RUNE_AUTHCODE_LEN];
        let err = validate_rune_bytes(&rune[..RUNE_AUTHCODE_LEN - 1]).unwrap_err();
        assert_eq!(err.to_string(), "rune is missing its 32-byte authcode");
        assert!(validate_rune_bytes(&rune).is_ok());

        rune.extend_from_slice(b"method=getinfo");
        assert!(validate_rune_bytes(&rune).is_ok());
        rune.extend_from_slice("&method=café".as_bytes());
        let err = validate_rune_bytes(&rune).unwrap_err();
        assert_eq!(err.to_string(), "rune restrictions must be ASCII");
    }

    #[test]
    fn test_unknown_fields_are_missing() {
        use runeauth::Check;

        let ctx = Context {
            method: "getinfo".into(),
            pubkey: String::new(),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        for clause in [
            "unknown/value",
            "unknown{z",
            "unknown=",
            "unknown^",
            "unknown$",
            "unknown~",
            "unknown<1",
            "unknown>1",
            "unknown}a",
            "unknown!",
            "unknown#note",
        ] {
            let restriction = Restriction::try_from(clause).unwrap();
            assert_eq!(
                ctx.check_alternative(&restriction.alternatives[0]).is_ok(),
                matches!(clause, "unknown!" | "unknown#note"),
                "{clause}"
            );
        }
    }

    #[test]
    fn test_unknown_field_allows_matching_alternative() {
        let restriction = Restriction::try_from("unknown/value|method=getinfo").unwrap();
        let mut ctx = Context {
            method: "getinfo".into(),
            pubkey: String::new(),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(restriction.test(ctx.clone()).is_ok());

        ctx.method = "pay".into();
        assert!(restriction.test(ctx).is_err());
    }

    #[test]
    fn test_parse_restrictions_rejects_non_ascii_alternatives() {
        let restrictions = vec![vec!["method=getinfo", "method=café"]];
        assert!(matches!(
            super::parse_restrictions(restrictions),
            Err(runeauth::RuneError::ValueError(_))
        ));
    }

    #[test]
    fn test_carve_rejects_non_ascii_restrictions() {
        use super::Restrictor;

        #[derive(Clone, Copy)]
        struct NonAscii;

        impl Restrictor for NonAscii {
            fn generate(self) -> Result<Vec<Restriction>, runeauth::RuneError> {
                let alt = super::alternative("method", Condition::Equal, "café")?;
                Ok(vec![Restriction::new(vec![alt])?])
            }
        }

        let master = Rune::new_master_rune(&[0; 32], vec![], None, None).unwrap();
        assert!(RuneFactory::carve(&master, &[NonAscii]).is_err());
    }

    #[test]
    fn test_carve_readonly_rune() {
        let seed = [0; 32];
        let mr = Rune::new_master_rune(&seed, vec![], None, None).unwrap();

        // Carve a new rune from the master rune with given restrictions.
        let carved = RuneFactory::carve(&mr, &[DefRules::ReadOnly]).unwrap();

        let carved_byt = general_purpose::URL_SAFE.decode(&carved).unwrap();
        let carved_restr = String::from_utf8(carved_byt[32..].to_vec()).unwrap(); // Strip off the authcode to inspect the restrictions.
        assert_eq!(carved_restr, *"method^Get|method^List");

        let carved_rune = Rune::from_base64(&carved).unwrap();
        assert!(mr.is_authorized(&carved_rune));
    }

    #[test]
    fn test_carve_disjunction_rune() {
        let seed = [0; 32];
        let mr = Rune::new_master_rune(&seed, vec![], None, None).unwrap();

        // Carve a new rune from the master rune with given restrictions.
        let carved =
            RuneFactory::carve(&mr, &[DefRules::Add(&[DefRules::ReadOnly, DefRules::Pay])])
                .unwrap();

        let carved_byt = general_purpose::URL_SAFE.decode(&carved).unwrap();
        let carved_restr = String::from_utf8(carved_byt[32..].to_vec()).unwrap(); // Strip off the authcode to inspect the restrictions.
        assert_eq!(carved_restr, *"method^Get|method^List|method=pay");

        let carved_rune = Rune::from_base64(&carved).unwrap();
        assert!(mr.is_authorized(&carved_rune));
    }

    #[test]
    fn test_defrules_display() {
        let r = DefRules::Pay;
        assert_eq!(format!("{}", r), "pay");
        let r = DefRules::Add(&[DefRules::Pay]);
        assert_eq!(format!("{}", r), "pay");
        let r = DefRules::Add(&[DefRules::Pay, DefRules::ReadOnly]);
        assert_eq!(format!("{}", r), "pay|readonly");
    }

    #[test]
    fn test_context_check() {
        let seedsecret = &[0; 32];
        let mr = Rune::new_master_rune(seedsecret, vec![], None, None).unwrap();

        // r1 restrictions: "pubkey=020000000000000000"
        let r1 = Rune::new(
            mr.authcode(),
            vec![Restriction::new(vec![Alternative::new(
                String::from("pubkey"),
                Condition::Equal,
                String::from("020000000000000000"),
                false,
            )
            .unwrap()])
            .unwrap()],
            None,
            None,
        )
        .unwrap();

        // r2 restrictions: "method=GetInfo"
        let r2 = Rune::new(
            mr.authcode(),
            vec![Restriction::new(vec![Alternative::new(
                String::from("method"),
                Condition::Equal,
                String::from("GetInfo"),
                false,
            )
            .unwrap()])
            .unwrap()],
            None,
            None,
        )
        .unwrap();

        // r3 restrictions: "pubkey!"
        let r3 = Rune::new(
            mr.authcode(),
            vec![Restriction::new(vec![Alternative::new(
                String::from("pubkey"),
                Condition::Missing,
                String::new(),
                false,
            )
            .unwrap()])
            .unwrap()],
            None,
            None,
        )
        .unwrap();

        // r4 restriction: "method!"
        let r4 = Rune::new(
            mr.authcode(),
            vec![Restriction::new(vec![Alternative::new(
                String::from("method"),
                Condition::Missing,
                String::new(),
                false,
            )
            .unwrap()])
            .unwrap()],
            None,
            None,
        )
        .unwrap();

        // These should succeed.
        // Check with method="", pubkey=020000000000000000
        let ctx = Context {
            method: String::new(),
            pubkey: String::from("020000000000000000"),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r1.are_restrictions_met(ctx).is_ok());
        // Check with method="ListFunds", pubkey=020000000000000000
        let ctx = Context {
            method: String::from("ListFunds"),
            pubkey: String::from("020000000000000000"),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r1.are_restrictions_met(ctx).is_ok());
        // Check with method="GetInfo", pubkey=""
        let ctx = Context {
            method: String::from("GetInfo"),
            pubkey: String::new(),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r2.are_restrictions_met(ctx).is_ok());
        // Check with method="GetInfo", pubkey="020000000000000000"
        let ctx = Context {
            method: String::from("GetInfo"),
            pubkey: String::from("020000000000000000"),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r2.are_restrictions_met(ctx).is_ok());
        // Check with method="GetInfo", pubkey=""
        let ctx = Context {
            method: String::from("GetInfo"),
            pubkey: String::new(),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r3.are_restrictions_met(ctx).is_ok());
        // Check with method="", pubkey="020000"
        let ctx = Context {
            method: String::new(),
            pubkey: String::from("020000000000000000"),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r4.are_restrictions_met(ctx).is_ok());

        // These should fail.
        // Check with method="ListFunds", pubkey=030000, wrong pubkey.
        let ctx = Context {
            method: String::from("ListFunds"),
            pubkey: String::from("030000"),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r1.are_restrictions_met(ctx).is_err());
        // Check with method="ListFunds", pubkey=030000, wrong method.
        let ctx = Context {
            method: String::from("ListFunds"),
            pubkey: String::from("030000"),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r2.are_restrictions_met(ctx).is_err());
        // Check with pubkey=030000, pubkey present.
        let ctx = Context {
            method: String::new(),
            pubkey: String::from("030000"),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r3.are_restrictions_met(ctx).is_err());
        // Check with method="GetInfo", method present.
        let ctx = Context {
            method: String::from("GetInfo"),
            pubkey: String::new(),
            time: SystemTime::now(),
            unique_id: String::new(),
        };
        assert!(r4.are_restrictions_met(ctx).is_err());
    }
}
