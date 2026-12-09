package com.example.shop.catalog.dto;

import java.math.BigDecimal;
import java.util.List;

/** Request and response shapes of the catalog. */
public final class ProductDtos {
    private ProductDtos() {}

    public record ProductRequest(String name, BigDecimal price) {}

    public record ProductResponse(long id, String name, BigDecimal price, List<String> tags) {}
}
