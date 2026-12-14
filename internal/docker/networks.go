package docker

import (
	"errors"

	"stamus-ctl/internal/logging"

	"github.com/moby/moby/api/types/network"
	"github.com/moby/moby/client"
)

func GetNetworkIdByName(name string) (string, error) {
	var networks []network.Summary
	err := WithRetrySimple(func() error {
		result, listErr := cli.NetworkList(ctx, client.NetworkListOptions{})
		networks = result.Items
		return listErr
	}, "list-networks")
	if err != nil {
		return "", err
	}

	for _, network := range networks {
		if network.Name == name {
			logging.Sugar.Debugw("network found", "network.ID", network.ID,
				"network.Name", network.Name, "name", name)
			return network.ID, nil
		}
	}

	logging.Sugar.Debugw("network not found", "networks", networks, "name", name)
	return "", errors.New("network not found")
}
