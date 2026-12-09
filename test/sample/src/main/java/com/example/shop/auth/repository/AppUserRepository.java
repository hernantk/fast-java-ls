package com.example.shop.auth.repository;

import com.example.shop.auth.entity.AppUser;

import java.util.Optional;

public interface AppUserRepository {
    Optional<AppUser> findByEmail(String email);

    AppUser save(AppUser user);
}
