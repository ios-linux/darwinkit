# tests/ipclat/modes.sh: the series run.sh and ref-mac.sh run, "MODE N MS TIMEOUT_S" (MS: idle ms between samples:
# an idle receiver has to be woken, as an app's request to a daemon mostly finds it; 0: back to back). QUICK=1 fewer.
q=${QUICK:-0}
IPCLAT_MODES=(
	"trap $([ $q = 1 ] && echo 200 || echo 1000) 0 90"
	"mach $([ $q = 1 ] && echo 200 || echo 1000) 0 90"
	"mach $([ $q = 1 ] && echo 50 || echo 200) 20 90"
	"machx $([ $q = 1 ] && echo 50 || echo 200) 20 90"
	"machxc $([ $q = 1 ] && echo 50 || echo 200) 20 90"
	"machool $([ $q = 1 ] && echo 50 || echo 200) 20 90"
	"xsend $([ $q = 1 ] && echo 50 || echo 200) 1 90"
	"xpc $([ $q = 1 ] && echo 50 || echo 200) 20 90"
	"nsxpc $([ $q = 1 ] && echo 50 || echo 200) 20 90"
	"connect $([ $q = 1 ] && echo 20 || echo 50) 20 90"
	"spawn $([ $q = 1 ] && echo 4 || echo 10) 200 90"
	"ondemand $([ $q = 1 ] && echo 4 || echo 10) 1200 90"
	"sys $([ $q = 1 ] && echo 20 || echo 50) 20 180"
)
# ONLY="xpc sys": just those modes
if [ -n "${ONLY:-}" ]; then
	_m=(); for _x in "${IPCLAT_MODES[@]}"; do case " $ONLY " in *" ${_x%% *} "*) _m+=("$_x") ;; esac; done; IPCLAT_MODES=("${_m[@]}")
fi
