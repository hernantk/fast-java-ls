package com.example.shop.auth.controller;

import com.example.shop.auth.usecase.AuthService;
import com.example.shop.auth.usecase.AuthService.Session;
import lombok.RequiredArgsConstructor;

@RequiredArgsConstructor
public class AuthController {

    private final AuthService authService;

    public Session login(String email, String password, String ip) {
        return authService.login(email, password, ip);
    }

    public Session loginLowerCase(String email, String password) {
        return authService.login(email.toLowerCase(), password, "local");
    }
}
