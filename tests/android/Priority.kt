package fixture

enum class Priority(val wire: Int, val enabled: Boolean) {
    LOW(41, false),
    NORMAL(-7, true),
    URGENT(900, true)
}
