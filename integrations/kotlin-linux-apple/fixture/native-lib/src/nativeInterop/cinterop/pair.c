#include "pair.h"
ProbePair probe_pair(int32_t n) { return (ProbePair){(1LL << 36) + n, -19}; }
int64_t probe_sum(ProbePair p) { return p.wide + p.small; }
