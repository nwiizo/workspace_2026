    use super::*;

    fn users() -> FastMap<String, Arc<User>> {
        FastMap::from_iter([(
            "owner".to_owned(),
            Arc::new(User {
                id: "owner".to_owned(),
                status: "active".to_owned(),
                ..Default::default()
            }),
        )])
    }

    fn authorization() -> ImageAuthorization {
        ImageAuthorization {
            owner_user_id: "owner".to_owned(),
            secret_key_hash: "11".repeat(32),
            media_type: "image/jpeg".to_owned(),
        }
    }

    #[test]
    fn a_sql_result_read_before_invalidation_cannot_repopulate_the_cache() {
        let users = users();
        let mut cache = ImageAuthorizationCache::default();
        let (generation, _) = cache.lookup("image", &users);
        cache.invalidate();
        cache.insert(generation, "image", authorization());
        assert!(cache.lookup("image", &users).1.is_none());
    }

    #[test]
    fn cached_authorization_requires_a_current_active_owner() {
        let mut users = users();
        let mut cache = ImageAuthorizationCache::default();
        cache.insert(0, "image", authorization());
        assert!(cache.lookup("image", &users).1.is_some());Arc::make_mut(
        users.get_mut("owner").unwrap()).status = "deleted".to_owned();
        assert!(cache.lookup("image", &users).1.is_none());
        users.clear();
        assert!(cache.lookup("image", &users).1.is_none());
    }

    #[test]
    fn invalidation_advances_generation_and_a_new_read_can_be_cached() {
        let users = users();
        let mut cache = ImageAuthorizationCache::default();
        cache.insert(0, "image", authorization());
        cache.invalidate();
        let (generation, value) = cache.lookup("image", &users);
        assert_eq!(generation, 1);
        assert!(value.is_none());
        cache.insert(generation, "image", authorization());
        let value = cache.lookup("image", &users).1.unwrap();
        assert_eq!(value.secret_key_hash, "11".repeat(32));
        assert_eq!(value.media_type, "image/jpeg");
        cache.invalidate();
        assert_eq!(cache.generation, 2);
    }

    #[test]
    #[ignore = "V105: allocates the full 200000-entry cache; run on hdymac"]
    fn cache_clears_when_the_actual_entry_limit_is_reached() {
        let mut cache = ImageAuthorizationCache::default();
        for index in 0..=IMAGE_AUTHORIZATION_CACHE_LIMIT {
            cache.insert(cache.generation, &format!("image-{index}"), authorization());
            assert!(cache.entries.len() <= IMAGE_AUTHORIZATION_CACHE_LIMIT);
        }
        assert_eq!(cache.entries.len(), 1);
    }
