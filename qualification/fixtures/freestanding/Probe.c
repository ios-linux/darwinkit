int probe_value(void) {
    return 42;
}

int main(void) {
    return probe_value() == 42 ? 0 : 1;
}
