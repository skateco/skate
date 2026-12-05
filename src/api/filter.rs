//! Which objects a list returns (openspec change `web-ui-api-groundwork`, design D3).
use crate::get::GetObjectArgs;

/// A namespace and name filter for a list. Empty strings count as no filter. Listing every
/// namespace (`get -A`) is the same as giving no namespace: both leave out only skate's
/// internal `skate` namespace.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Filter {
    pub namespace: Option<String>,
    pub name: Option<String>,
}

impl Filter {
    /// The namespace to match, empty for any.
    pub(crate) fn namespace(&self) -> &str {
        self.namespace.as_deref().unwrap_or_default()
    }

    /// The name to match, empty for any.
    pub(crate) fn name(&self) -> &str {
        self.name.as_deref().unwrap_or_default()
    }

    /// Whether an object in `namespace`, known by `id` or `name`, passes the filter. With
    /// neither a namespace nor a name, objects in the `skate` namespace don't.
    pub(crate) fn matches(&self, namespace: &str, id: &str, name: &str) -> bool {
        let (ns, want) = (self.namespace(), self.name());
        if !ns.is_empty() && namespace != ns {
            return false;
        }
        if !want.is_empty() && id != want && name != want {
            return false;
        }
        !(ns.is_empty() && want.is_empty() && namespace == "skate")
    }
}

impl From<&GetObjectArgs> for Filter {
    fn from(args: &GetObjectArgs) -> Self {
        Filter {
            namespace: args.namespace.clone(),
            name: args.id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skate::ConfigFileArgs;

    fn filter(namespace: Option<&str>, name: Option<&str>) -> Filter {
        Filter {
            namespace: namespace.map(str::to_string),
            name: name.map(str::to_string),
        }
    }

    #[test]
    fn no_filter_matches_everything_but_the_skate_namespace() {
        let f = filter(None, None);
        assert!(f.matches("default", "a", "a"));
        assert!(f.matches("team", "a", "a"));
        assert!(!f.matches("skate", "coredns", "coredns"));
        // empty strings are no filter either
        assert!(!filter(Some(""), Some("")).matches("skate", "x", "x"));
    }

    #[test]
    fn a_namespace_matches_only_that_namespace_including_skate() {
        assert!(filter(Some("team"), None).matches("team", "a", "a"));
        assert!(!filter(Some("team"), None).matches("default", "a", "a"));
        assert!(filter(Some("skate"), None).matches("skate", "coredns", "coredns"));
    }

    #[test]
    fn a_name_matches_by_id_or_name_in_any_namespace() {
        let f = filter(None, Some("web"));
        assert!(f.matches("default", "web", "web-abc"));
        assert!(f.matches("team", "web.team", "web"));
        assert!(!f.matches("default", "api", "api"));
        assert!(f.matches("skate", "web", "web"));
    }

    #[test]
    fn all_namespaces_is_the_same_as_no_namespace() {
        let args = |all_namespaces: bool| GetObjectArgs {
            config: ConfigFileArgs {
                skateconfig: String::new(),
                context: None,
            },
            namespace: None,
            all_namespaces,
            neat: false,
            id: None,
            output: None,
        };
        assert_eq!(Filter::from(&args(true)), Filter::from(&args(false)));
        assert!(!Filter::from(&args(true)).matches("skate", "x", "x"));
    }
}
