package nix

import "github.com/spf13/cobra"

func NixCmd() *cobra.Command {
	cmd := &cobra.Command{
		Use:   "nix",
		Short: "Manage NixOS-based deployments",
		Long: `Manage NixOS-based deployments.

The nix command provides tools for initializing, switching, and
managing NixOS-based Stamus appliance deployments. It generates
NixOS configuration from templates and applies it via nixos-rebuild.

Examples:
  # Initialize a new NixOS deployment
  nmxstamusctl nix init

  # Apply NixOS configuration
  nmxstamusctl nix switch

  # Preview what would change before switching
  nmxstamusctl nix diff

  # Update templates to a newer version
  nmxstamusctl nix update --version 1.2.3

  # Build a throwaway VM to test configuration
  nmxstamusctl nix build-vm --run

  # Show configuration and system status
  nmxstamusctl nix status

  # Generate an installable ISO
  nmxstamusctl nix iso

  # Run the ISO in QEMU
  nmxstamusctl nix iso-run

  # Convert an existing system to NixOS (advanced)
  nmxstamusctl nix infect
`,
	}

	cmd.AddCommand(initCmd())
	cmd.AddCommand(switchCmd())
	cmd.AddCommand(testCmd())
	cmd.AddCommand(isoCmd())
	cmd.AddCommand(isoRunCmd())
	cmd.AddCommand(infectCmd())
	cmd.AddCommand(diffCmd())
	cmd.AddCommand(updateCmd())
	cmd.AddCommand(buildVMCmd())
	cmd.AddCommand(statusCmd())

	return cmd
}
