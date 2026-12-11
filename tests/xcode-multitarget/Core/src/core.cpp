#include "corelib.h"
#include <numeric>
#include <string>
#include <vector>

int corelib_sum(const int *values, int count) {
    std::vector<int> v(values, values + count);
    if (auto total = std::accumulate(v.begin(), v.end(), 0); total >= 0) return corelib_scale(total);
    return -1;
}

const char *corelib_version(void) {
    static const std::string version = std::string("corelib-") + std::to_string(__cplusplus);
    return version.c_str();
}
