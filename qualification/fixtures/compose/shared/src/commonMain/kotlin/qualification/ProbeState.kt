package qualification

internal data class ProbeState(val count: Int = 42) {
    val label: String get() = "Compose reference $count"
    val isInitial: Boolean get() = count == 42

    fun incremented(): ProbeState = copy(count = count + 1)
}
