package com.example.shop.auth.entity;

import lombok.Getter;
import lombok.Setter;

import java.time.OffsetDateTime;
import java.util.UUID;

/** A user who can sign in. Accessors come from Lombok. */
@Getter
@Setter
public class AppUser {
    private UUID id;
    private String email;
    private String passwordHash;
    private boolean active;
    private OffsetDateTime lastSignInAt;
}
