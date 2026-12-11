#pragma once
#include <stdint.h>
typedef struct { int64_t wide; int32_t small; } ProbePair;
ProbePair probe_pair(int32_t n);
int64_t probe_sum(ProbePair pair);
