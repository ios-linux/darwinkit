#include <stdint.h>

namespace {
template<typename Number>
Number product(Number left, Number right) {
    return left * right;
}
}

extern "C" int32_t qualificationCppProduct(int32_t left, int32_t right) {
    return product(left, right);
}
