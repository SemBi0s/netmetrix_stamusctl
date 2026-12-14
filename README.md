# nmxstamusctl

> **Important**: This repository contains the CLI tool only. Configuration templates are maintained in the separate [netmetrix_stamusctl-templates repository](https://github.com/SemBi0s/netmetrix_stamusctl-templates). Template-related issues should be reported there.

## Table of Contents

- [Description](#description)
- [Installation](#installation)
- [Quick Start](#quick-start)
- [Usage](#usage)
- [Architecture](#architecture)
- [Template System](#template-system)
- [Commands Reference](#commands-reference)
- [NixOS Support](#nixos-support)
- [Daemon Mode (stamusd)](#daemon-mode-stamusd)
- [Contributing](#contributing)
- [License](#license)
- [Support](#support)
- [Acknowledgments](#acknowledgments)

## Description

**nmxstamusctl** is the Netmetrix fork of [stamusctl](https://github.com/StamusNetworks/stamusctl) by Stamus Networks. It is a comprehensive Command-Line Interface application written in Go that provides powerful functionalities to manage and deploy the Stamus security stack. It serves as the primary management tool for Stamus Network Detection and Response (NDR) deployments.

Key features include:

- **Configuration Management**: Manage Stamus stack configuration files with template-based approach
- **Stack Deployment**: Deploy and manage containerized Stamus stack using Docker Compose
- **Template System**: Built-in template system for configuration management with support for external templates
- **Registry Integration**: Support for public and private container registries
- **PCAP Analysis**: Built-in PCAP file reading capabilities for network traffic analysis
- **Daemon Mode**: REST API server (`stamusd`) for remote management

**stamusd** is the companion daemon that provides a REST API with functionalities similar to nmxstamusctl, enabling remote management and automation.
You can find its API documentation [here](./cmd/daemon/docs/swagger.json).

For comprehensive documentation, visit [https://docs.clearndr.io/](https://docs.clearndr.io/).

## Installation

nmxstamusctl can be installed through multiple methods:

### Quick Installation

**Direct Download:**

```bash
# Download the latest release
wget https://github.com/SemBi0s/netmetrix_stamusctl/releases/latest/download/nmxstamusctl-linux-amd64
chmod +x nmxstamusctl-linux-amd64
sudo mv nmxstamusctl-linux-amd64 /usr/local/bin/nmxstamusctl
```

### Build from Source

```bash
# Clone the repository
git clone https://github.com/SemBi0s/netmetrix_stamusctl.git
cd netmetrix_stamusctl

# Build nmxstamusctl CLI
STAMUS_APP_NAME=nmxstamusctl go build -o ./nmxstamusctl ./cmd

# Build stamusd daemon
go build -o ./stamusd ./cmd
```

**Using Make:**

```bash
# Build both CLI and daemon
make all

# Build only CLI
make cli

# Build only daemon
make daemon
```

**Windows Build:**

```powershell
make all CLI_NAME=nmxstamusctl.exe DAEMON_NAME=./stamusd.exe CURRENT_DIR=. HOST_OS=windows HOST_ARCH=amd64 VERSION=$(cat VERSION) GIT_COMMIT=$(git rev-parse HEAD)
```

### Nix/NixOS

For NixOS users, a Nix flake is available for integration into your system configuration:

```nix
# In your flake.nix inputs
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nmxstamusctl.url = "github:SemBi0s/netmetrix_stamusctl";
    # ... other inputs
  };

  outputs = { self, nixpkgs, nmxstamusctl, ... }: {
    nixosConfigurations.your-hostname = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        # ... your other modules
        {
          environment.systemPackages = with pkgs; [
            nmxstamusctl.packages.x86_64-linux.default
            # ... other packages
          ];
        }
      ];
    };
  };
}
```

Or install directly for testing:

```bash
# Install using nix profile
nix profile install github:SemBi0s/netmetrix_stamusctl

# Or run directly
nix run github:SemBi0s/netmetrix_stamusctl
```

### Coming from stamusctl

Only the command name changes: existing configurations (`config` folders, `~/.config/stamus`) and templates are used as they are.

- The `stamusctl` command is not installed any more; use `nmxstamusctl` in scripts. Do not rename the binary back: it recognises command-line mode by its own name.
- Parameters read from the environment use the command name as prefix: `STAMUSCTL_…` becomes `NMXSTAMUSCTL_…`.
- If a script sets `STAMUS_APP_NAME` or `STAMUSCTL_NAME` to `stamusctl`, change the value to `nmxstamusctl`: with the old value, command-line mode is not recognised either.
- `STAMUSCTL_SURICATA_IMAGE`, `STAMUSCTL_CONFIG_PATH`, `STAMUSCTL_NAME` and the daemon `stamusd` keep their names.


## Quick Start

### Basic Usage

```bash
# Initialize a new configuration with default settings
nmxstamusctl compose init

# Initialize with custom network interface
nmxstamusctl compose init suricata.interfaces=eth0

# Get current configuration
nmxstamusctl config get

# Update configuration parameters
nmxstamusctl config set suricata.interfaces=eth1

# Start the stack in detached mode
nmxstamusctl compose up -d

# Process a PCAP file
nmxstamusctl compose readpcap /path/to/capture.pcap

# Stop the stack
nmxstamusctl compose down
```

### Advanced Configuration

```bash
# Initialize with custom values file
nmxstamusctl compose init --values values.yaml

# Use custom configuration directory
nmxstamusctl compose init --config /path/to/config

# Login to private registry
nmxstamusctl login --registry registry.example.com --user username --pass password

# Update stack to specific version
nmxstamusctl compose update --version v2.1.0

# Get template configuration keys
nmxstamusctl template keys --template /path/to/template
```

## Architecture

nmxstamusctl leverages a template-based architecture to manage complex security stack configurations:

- **Template Consumer**: nmxstamusctl consumes templates from the [netmetrix_stamusctl-templates repository](https://github.com/SemBi0s/netmetrix_stamusctl-templates)
- **Separation of Concerns**: Templates are maintained separately from the CLI tool for independent development
- **Registry Support**: Templates can be pulled from public/private container registries
- **Go Templates**: Uses Go's powerful template engine with Sprig functions for dynamic configuration

### Template Repository Structure

Templates are organized in the [netmetrix_stamusctl-templates repository](https://github.com/SemBi0s/netmetrix_stamusctl-templates):

- Template definitions and configurations
- Version-specific templates
- Documentation for template usage
- **Issue tracking for template-related problems**

## Template System

nmxstamusctl is a **template consumer** that uses configuration templates from the separate [netmetrix_stamusctl-templates repository](https://github.com/SemBi0s/netmetrix_stamusctl-templates). This separation allows for:

- **Independent Template Development**: Templates are maintained separately from the CLI tool
- **Template Versioning**: Templates can be updated independently of nmxstamusctl releases
- **Template Issues**: **All template-related issues, bugs, and feature requests should be reported to the [netmetrix_stamusctl-templates repository](https://github.com/SemBi0s/netmetrix_stamusctl-templates/issues), not this repository**

### How Templates Work

nmxstamusctl consumes templates to generate configuration files:

- **External Templates**: Primary templates are fetched from the [netmetrix_stamusctl-templates repository](https://github.com/SemBi0s/netmetrix_stamusctl-templates)
- **Default Template**: The default template used is "clearndr", hosted at [https://github.com/SemBi0s/netmetrix_stamusctl-templates/tree/main/data/clearndr](https://github.com/SemBi0s/netmetrix_stamusctl-templates/tree/main/data/clearndr)
- **Registry Integration**: Templates can be pulled from container registries
- **Version Management**: Support for different template versions via `--version` flag

## Usage

If you have the binary in your path, you can:

```
nmxstamusctl [commands] [flags] [args]
```

If not, you can:

```
./nmxstamusctl [commands] [flags] [args]
```

## Commands Reference

### Core Commands

#### `nmxstamusctl compose`

Manages containerized Stamus stack deployments using Docker Compose.

**Subcommands:**

- `init` - Initialize configuration files

    - `--config` / `-c` - Configuration directory path (default: "config")
    - `--values` / `-v` - Use values.yaml file for configuration
    - `--fromFile` / `-F` - Use file content as parameter values
    - `--default` / `-d` - Use default settings (deprecated - now default behavior)
    - `--expert` / `-E` - Enable expert mode for advanced configuration
    - `--template` / `-t` - Specify template folder path (hidden)
    - `--version` - Target template version (default: "latest")
    - `--registry` - Registry to pull templates from
    - `--bind` / `-b` - Bind local files to config folder (`/local:/config`)
    - `[key]=[value]` - Set configuration values (e.g., `suricata.interfaces=eth0`)
    - `clearndr` - Initialize ClearNDR container compose file (subcommand)

- `update` - Update configuration to newer version

    - `--config` / `-c` - Configuration directory path
    - `--version` - Target version (default: "latest")
    - `--template` / `-t` - Template folder path (hidden)

- `readpcap` - Process PCAP files
    - `--config` / `-c` - Configuration directory path
    - `<pcap_file>` - Path to PCAP file (required argument)

**Docker Compose Commands:**

- `up` - Start the stack

    - `--config` / `-c` - Configuration directory path
    - `--detach` - Run in detached mode
    - `--build` - Build images before starting

- `down` - Stop the stack

    - `--config` / `-c` - Configuration directory path
    - `--volumes` - Remove named volumes
    - `--remove-orphans` - Remove undefined containers

- `restart` - Restart services

    - `--config` / `-c` - Configuration directory path

- `ps` - List running containers

    - `--config` / `-c` - Configuration directory path
    - `--services` - Display services
    - `--quiet` - Only display container IDs
    - `--format` - Format output

- `logs` - View service logs

    - `--config` / `-c` - Configuration directory path
    - `--timestamps` - Show timestamps
    - `--tail` - Number of lines to show from end
    - `--since` - Show logs since timestamp
    - `--until` - Show logs until timestamp
    - `--follow` - Follow log output
    - `--details` - Show extra details

- `exec` - Execute command in running container

    - `--config` / `-c` - Configuration directory path
    - `--detach` - Run in detached mode
    - `--privileged` - Give extended privileges
    - `--user` - Username or UID
    - `--workdir` - Working directory
    - `--env` - Set environment variables
    - `--no-tty` / `-T` - Disable pseudo-TTY allocation (`--no-TTY` still works)
    - `--dry-run` - Execute command in dry run mode
    - `--index` - Index of container if multiple instances

- `pull` - Pull service images

    - `--config` / `-c` - Configuration directory path
    - `--ignore-buildable` - Ignore buildable images
    - `--ignore-pull-failures` - Ignore pull failures
    - `--include-deps` - Include dependencies
    - `--quiet` - Pull without printing progress

- `images` - List images
    - `--config` / `-c` - Configuration directory path
    - `--format` - Format output
    - `--quiet` - Only display image IDs

#### `nmxstamusctl config`

Manages configuration files and parameters.

**Subcommands:**

- `get` - Display configuration values (also default when no subcommand specified)

    - `--config` / `-c` - Configuration directory path
    - `[key]...` - Get specific configuration values
    - `content` - Get configuration file architecture
    - `keys` - Get configuration parameter keys
        - `--markdown` - Output in Markdown format

- `set` - Modify configuration

    - `--config` / `-c` - Configuration directory path
    - `--values` / `-v` - Values file to use
    - `--reload` - Reload configuration, don't keep arbitrary parameters
    - `--apply` - Apply configuration changes
    - `--fromFile` / `-F` - Use file content as parameter values
    - `[key]=[value]...` - Set configuration values
    - `content` - Set configuration files
        - `[host_folder]:[config_folder]` - Bind specific configuration files

- `list` - List available configurations

- `clear` - Clear configuration values

    - `--config` / `-c` - Configuration directory path

- `version` - Get configuration version
    - `--config` / `-c` - Configuration directory path

#### `nmxstamusctl template`

Manages configuration templates.

**Subcommands:**

- `keys` - List available template keys
    - `--template` / `-t` - Template folder path (required)
    - `--markdown` - Output in Markdown format

#### `nmxstamusctl login`

Manages authentication with container registries.

**Options:**

- `--registry` - Registry URL (required)
- `--user` - Username (required)
- `--pass` - Password (required)
- `--verif` - Verify registry connectivity (default: true)

#### `nmxstamusctl version`

Display version information including build commit and architecture.

#### `nmxstamusctl nix`

Manages NixOS-based Stamus appliance deployments. Generates NixOS configuration from templates and applies it via `nixos-rebuild`.

**Subcommands:**

- `init` - Initialize NixOS configuration from templates

    - `--config` / `-c` - Configuration output directory (default: "config")
    - `--values` / `-v` - Path to a values.yaml file
    - `--fromFile` / `-F` - Use file content as parameter values
    - `--expert` / `-E` - Expert mode for advanced configuration
    - `--version` - Template version (default: "latest")
    - `--registry` - Registry to pull templates from
    - `--bind` / `-b` - Bind local files to config (`/local:/config`)
    - `[template]` - Template to fetch from the registry (default: "clearndr")
    - `[key]=[value]` - Set configuration parameters
    - `clearndr` - Init ClearNDR NixOS configuration (subcommand)

- `switch` - Apply NixOS configuration via `nixos-rebuild switch`

    - `--config` / `-c` - Configuration directory path

- `test` - Run `.sh` and `.nix` test scripts from `<config>/tests/`

    - `--config` / `-c` - Configuration directory path
    - `--filter` / `-f` - Glob pattern to filter test files

- `diff` - Preview package changes between current system and pending configuration

    - `--config` / `-c` - Configuration directory path

- `update` - Update NixOS configuration templates to a newer version

    - `--config` / `-c` - Configuration directory path
    - `--version` - Target template version (default: "latest")
    - `--interactive` - Interactive parameter review

- `build-vm` - Build a throwaway QEMU VM from the NixOS configuration

    - `--config` / `-c` - Configuration directory path
    - `--run` - Launch the VM after building

- `status` - Show NixOS configuration and system status

    - `--config` / `-c` - Configuration directory path

- `iso` - Generate a NixOS ISO image from configuration

    - `--config` / `-c` - Configuration directory path
    - `--output` / `-o` - Output directory (default: ".")

- `iso-run` - Launch a built ISO in QEMU

    - `--config` / `-c` - Configuration directory path
    - `--output` / `-o` - Directory with ISO build result (default: ".")
    - `--memory` / `-m` - RAM in megabytes (default: 4096)
    - `--cores` - CPU cores (default: 2)
    - `--kvm` - Enable KVM hardware acceleration (default: true)

- `infect` - Convert current system to NixOS (not yet implemented)

    - `--config` / `-c` - Configuration directory path

See [`cmd/ctl/nix/README.md`](cmd/ctl/nix/README.md) for detailed documentation.

### Daemon Commands (`stamusd`)

#### `stamusd run`

Start the daemon REST API server.

**Options:**

- `--verbose` - Set verbosity level (0-3)

#### `stamusd version`

Display daemon version information.

### Global Options

- `--verbose` - Set verbosity level (0-3)
- `--help` - Show help information

## NixOS Support

nmxstamusctl provides first-class NixOS support through both the `nix` CLI command family and a Nix flake for building, testing, and deploying.

### Flake Outputs

The root `flake.nix` (inputs: `nixpkgs` nixos-26.11, `flake-utils`) provides:

| Output | System | Description |
|--------|--------|-------------|
| `packages.default` | all | nmxstamusctl binary (static, CGO_ENABLED=0) |
| `devShells.default` | all | Dev shell (go, golangci-lint, gofumpt, air, etc.) |
| `packages.x86_64-linux.iso` | x86_64-linux | Bootable live ISO with LXQt desktop and nmxstamusctl |
| `checks.x86_64-linux.nixos-test` | x86_64-linux | VM integration test (template rendering + nixos-rebuild) |
| `checks.x86_64-linux.iso-test` | x86_64-linux | ISO graphical environment test |

### Live ISO

A bootable NixOS ISO with nmxstamusctl pre-installed and a LXQt graphical desktop:

```bash
make nix-iso                   # Build the ISO
make nix-iso-run               # Build and launch in QEMU
```

See [`nix/README.md`](nix/README.md) for ISO configuration details.

### NixOS Integration Tests

VM-based tests run in ephemeral QEMU VMs via the NixOS test framework:

```bash
make nix-test-syntax           # Validate .nix file syntax
make nix-test-vm               # Template rendering + nixos-rebuild test
make nix-test-iso              # ISO graphical environment test
make nix-test-vm-docker        # VM test in Docker (no NixOS host required)
make nix-test-cmd-docker       # Full init+test pipeline in Docker
```

See [`tests/nixos/README.md`](tests/nixos/README.md) for test details and fixture documentation.

## Daemon Mode (stamusd)

The `stamusd` daemon provides a REST API for remote management of Stamus stacks. It offers similar functionality to the CLI but through HTTP endpoints.

### Starting the Daemon

```bash
# Start the daemon
./stamusd run

# Start with custom configuration
./stamusd run --config /path/to/config
```

### API Documentation

The daemon provides a Swagger-documented REST API. Access the documentation at:

- Swagger JSON: `./cmd/daemon/docs/swagger.json`
- When running: `http://localhost:8080/swagger/index.html`

## Contributing

We welcome contributions to nmxstamusctl! Here's how you can help:

### Getting Started

1. **Fork the Repository**

    ```bash
    git clone https://github.com/SemBi0s/netmetrix_stamusctl.git
    cd netmetrix_stamusctl
    ```

2. **Set Up Development Environment**

    ```bash
    # Install dependencies
    go mod download

    # Install development tools
    go install github.com/cosmtrek/air@latest  # For live reloading
    go install github.com/swaggo/swag/cmd/swag@latest  # For API docs
    ```

3. **Build and Test**

    ```bash
    # Build the project
    make all

    # Run tests
    make test

    # Run with coverage
    make cover

    # Run linter
    golangci-lint run
    ```

### Development Guidelines

#### Code Style

- Follow Go best practices and conventions
- Use `gofmt` for code formatting
- Write comprehensive tests for new features
- Include documentation for public APIs

#### Template Development

- **Templates are maintained in a separate repository**: [netmetrix_stamusctl-templates](https://github.com/SemBi0s/netmetrix_stamusctl-templates)
- **Template contributions should be made to that repository, not this one**
- Follow the template structure and naming conventions defined in the template repository
- Test templates with different configuration scenarios
- **Report template issues to the [netmetrix_stamusctl-templates repository](https://github.com/SemBi0s/netmetrix_stamusctl-templates/issues)**

#### Commit Messages

We use [Conventional Commits](https://www.conventionalcommits.org/) format:

```
type(scope): description

[optional body]

[optional footer]
```

Examples:

- `feat: add template validation command`
- `fix: resolve configuration parsing issue`
- `docs: update installation instructions`

#### Testing

- Write unit tests for new functionality
- Test with external templates from the template repository
- Verify Docker Compose integration
- Test registry authentication

#### Pull Request Process

1. **Create a Feature Branch**

    ```bash
    git checkout -b feature/your-feature-name
    ```

2. **Make Your Changes**

    - Implement your feature or fix
    - Add/update tests as needed
    - Update documentation

3. **Test Your Changes**

    ```bash
    make test
    make cover
    ```

4. **Submit Pull Request**
    - Provide clear description of changes
    - Reference related issues
    - Include testing steps

### Areas for Contribution

- **CLI Features**: New commands, improved registry integration, authentication improvements
- **Bug Fixes**: Issues with configuration parsing, Docker integration, CLI functionality
- **Documentation**: Examples, use cases, API documentation, CLI help text
- **Testing**: Unit tests, integration tests, functional tests
- **Templates**: **Template-related contributions should be made to the [netmetrix_stamusctl-templates repository](https://github.com/SemBi0s/netmetrix_stamusctl-templates)**

### Reporting Issues

When reporting bugs or requesting features:

1. **Template Issues**: Report template-related problems to the [netmetrix_stamusctl-templates repository](https://github.com/SemBi0s/netmetrix_stamusctl-templates/issues)
2. **CLI Issues**: Report CLI tool issues to this repository
3. Check existing issues first
4. Use the appropriate issue template
5. Provide detailed reproduction steps
6. Include version information (`nmxstamusctl version`)
7. Share relevant configuration files (sanitized)

### Issue Categories

- **nmxstamusctl Repository**: CLI bugs, new CLI commands, authentication, registry integration, Docker Compose wrapper issues
- **netmetrix_stamusctl-templates Repository**: Template configuration issues, template bugs, new template requests, template documentation

### Development Environment

#### Prerequisites

- Go 1.26.12 or later
- Docker and Docker Compose
- Git

#### Optional Tools

- `air` for live reloading during development
- `golangci-lint` for code quality checks
- `make` for build automation

#### Project Structure

```
nmxstamusctl/
├── cmd/                 # Command-line interfaces
│   ├── ctl/            # CLI commands
│   └── daemon/         # Daemon API
├── internal/           # Internal packages
│   ├── handlers/       # Command handlers
│   ├── models/         # Data models
│   └── docker/         # Docker integration
├── pkg/                # Public packages
└── scripts/            # Build and utility scripts
```

### Code of Conduct

Please be respectful and inclusive when participating in the project. Follow our code of conduct and help create a welcoming environment for all contributors.

## License

This project is licensed under the GNU General Public License v3.0 (GPL-3.0). See the [LICENSE](LICENSE) file for details.

The GPL-3.0 license ensures that:

- You can use, modify, and distribute the software
- Any modifications must also be released under GPL-3.0
- The software is provided without warranty

For commercial licensing or questions about the license, please contact [Stamus Networks](https://www.stamus-networks.com/).

## Support

- **Documentation**:
    - Complete documentation at [https://docs.clearndr.io/](https://docs.clearndr.io/)
    - Inline help (`nmxstamusctl --help`)
    - This README for quick reference
- **Issues**:
    - **CLI Tool Issues**: Report bugs and request features on [GitHub Issues](https://github.com/SemBi0s/netmetrix_stamusctl/issues)
    - **Template Issues**: Report template problems to [netmetrix_stamusctl-templates Issues](https://github.com/SemBi0s/netmetrix_stamusctl-templates/issues)
- **Community**: Join discussions in our community channels
- **Professional Support**: Contact [Stamus Networks](https://www.stamus-networks.com/) for enterprise support

## Acknowledgments

- Built with [Cobra](https://github.com/spf13/cobra) for CLI functionality
- Uses [Gin](https://github.com/gin-gonic/gin) for REST API
- Template system powered by Go templates and [Sprig](https://github.com/Masterminds/sprig)
- Docker integration via [Docker Compose](https://github.com/docker/compose)
