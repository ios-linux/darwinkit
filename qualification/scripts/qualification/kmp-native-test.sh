#!/usr/bin/env bash
set -euo pipefail

evidence=$1
shift
[[ "$#" -gt 0 ]]
mkdir -p "$evidence"

case "${KMP_TEST_SUITE:-logic}" in
  logic)
    positive_test='*ProbeStateTest.*'
    negative_case=GuestInjectionTest.failurePropagatesInGuest
    negative_marker=QUALIFICATION_KOTLIN_NEGATIVE
    positive_cases=(ProbeStateTest.initialLabelAndRenderingState ProbeStateTest.incrementChangesTheLabelAndRenderingState)
    ;;
  compose-ui)
    positive_test='*ProbeComposeUiTest.probe*'
    negative_case=ProbeComposeUiTest.wrongLabelFailsComposeAssertion
    negative_marker=QUALIFICATION_COMPOSE_UI_NEGATIVE
    positive_cases=(ProbeComposeUiTest.probeCounterChangesThroughComposeSemantics)
    if [[ "${KMP_COMPOSE_INTERACTION_EXPECTED:-false}" == true ]]; then
      positive_cases+=(ProbeComposeUiTest.probeScrollsOpensDialogAndAnimates)
    fi
    ;;
  *)
    printf 'Unknown Kotlin Native test suite.\n' >&2
    exit 2
    ;;
esac

positive=0
negative=0
/usr/bin/time -p "$@" "--ktest_filter=$positive_test" 2>&1 \
  | tee "$evidence/positive.log" || positive=$?
QUALIFICATION_KOTLIN_INJECT_FAILURE=1 SIMCTL_CHILD_QUALIFICATION_KOTLIN_INJECT_FAILURE=1 \
  /usr/bin/time -p "$@" "--ktest_filter=*$negative_case" 2>&1 \
  | tee "$evidence/negative.log" || negative=$?
printf 'positive_exit=%s\nnegative_exit=%s\n' "$positive" "$negative" | tee "$evidence/exit.txt"
[[ "$positive" == 0 && "$negative" == 1 ]]
if grep -Fq 'x86sim spawn: still running after' "$evidence/negative.log"; then
  printf 'The injected assertion did not finish before the guest deadline.\n' >&2
  exit 1
fi
for test_case in "${positive_cases[@]}"; do
  grep -F "[       OK ] qualification.$test_case " "$evidence/positive.log"
done
grep -E "^\[  PASSED  \] ${#positive_cases[@]} tests?\." "$evidence/positive.log"
grep -F "[  FAILED  ] qualification.$negative_case" "$evidence/negative.log"
grep -F "$negative_marker" "$evidence/negative.log"
