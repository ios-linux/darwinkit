@file:OptIn(kotlinx.cinterop.ExperimentalForeignApi::class)
package fixture.binding
import probe.c.probe_pair
import probe.c.probe_sum
import probe.apple.ABIProbe

fun exercise(): Int {
    check(probe_sum(probe_pair(5)) == (1L shl 36) - 14)
    return ABIProbe.transform(7) { value -> value * 3 }
}
