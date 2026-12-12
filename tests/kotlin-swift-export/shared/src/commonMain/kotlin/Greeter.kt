package dev.darwinkit.shared

fun answer(): Int = 6 * 7

class Greeter(private val prefix: String) {
    fun greet(name: String): String = "$prefix, $name"
}
