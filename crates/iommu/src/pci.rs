//! PCI class codes shared between the kernel and `pcid`.
//!
//! The kernel programs the PCI MSI capability of an IOMMU function for its own fault or event
//! interrupt, so user-space PCI management must leave the MSI and MSI-X capabilities of an
//! IOMMU function alone while it enables driver devices.

/// PCI base class 08h, System Peripheral.
pub const CLASS_SYSTEM_PERIPHERAL: u8 = 0x08;

/// PCI subclass 06h under [`CLASS_SYSTEM_PERIPHERAL`]: an I/O memory management unit (IOMMU),
/// for example an AMD-Vi unit.
pub const SUBCLASS_IOMMU: u8 = 0x06;

/// Whether `class` and `subclass` name an IOMMU function (base class 08h, subclass 06h).
///
/// `pcid` must not disable MSI or MSI-X on such a function: the kernel may have programmed
/// it for the IOMMU's own fault or event interrupt.
///
/// # Examples
///
/// ```
/// assert!(ferric_iommu::pci::is_iommu(0x08, 0x06));
/// assert!(!ferric_iommu::pci::is_iommu(0x02, 0x00));
/// ```
pub const fn is_iommu(class: u8, subclass: u8) -> bool {
    class == CLASS_SYSTEM_PERIPHERAL && subclass == SUBCLASS_IOMMU
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_iommu_functions() {
        assert!(is_iommu(CLASS_SYSTEM_PERIPHERAL, SUBCLASS_IOMMU));
        assert!(is_iommu(0x08, 0x06));
        assert!(!is_iommu(0x08, 0x05));
        assert!(!is_iommu(0x06, 0x06));
        assert!(!is_iommu(0x02, 0x00));
    }
}
