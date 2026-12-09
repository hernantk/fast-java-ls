package com.example.shop.auth.usecase;

import com.example.shop.auth.entity.AppUser;
import com.example.shop.auth.repository.AppUserRepository;
import lombok.RequiredArgsConstructor;
import lombok.extern.slf4j.Slf4j;

import java.time.OffsetDateTime;
import java.util.Locale;
import java.util.UUID;

/** Signs users in. The logger and the constructor come from Lombok. */
@RequiredArgsConstructor
@Slf4j
public class AuthService {

    private final AppUserRepository users;
    private final PasswordChecker passwords;

    public record Session(UUID userId, String token) {}

    public interface PasswordChecker {
        boolean matches(String raw, String hash);
    }

    public Session login(String email, String password, String ip) {
        String normalized = email == null ? "" : email.trim().toLowerCase(Locale.ROOT);
        AppUser user = users.findByEmail(normalized).orElse(null);
        if (user == null || !user.isActive() || !passwords.matches(password, user.getPasswordHash())) {
            log.warn("Failed login for {} from {}", normalized, ip);
            throw new IllegalArgumentException("invalid credentials");
        }
        user.setLastSignInAt(OffsetDateTime.now());
        users.save(user);
        log.info("Login: user={}", user.getId());
        return new Session(user.getId(), UUID.randomUUID().toString());
    }
}
