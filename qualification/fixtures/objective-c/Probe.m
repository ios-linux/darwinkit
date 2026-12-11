// Compile-only probe. Each target uses the same source and no SDK headers.
const char *qualification_type_encoding(void) {
    return @encode(int);
}
