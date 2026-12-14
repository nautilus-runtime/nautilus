// Minimal NRI v0.12.2 peer for disposable native nodes.
package main

import (
	"bufio"
	"context"
	"fmt"
	"log"
	"net"
	"os"
	"strings"
	"time"

	"github.com/containerd/nri/pkg/api"
	"github.com/containerd/nri/pkg/net/multiplex"
	"github.com/containerd/ttrpc"
)

type peer struct {
	api.PluginService
	mode string
}

func (*peer) Configure(context.Context, *api.ConfigureRequest) (*api.ConfigureResponse, error) {
	return &api.ConfigureResponse{Events: 1<<3 | 1<<4 | 1<<7 | 1<<8 | 1<<9}, nil
}

func (*peer) Synchronize(_ context.Context, r *api.SynchronizeRequest) (*api.SynchronizeResponse, error) {
	for _, c := range r.Containers {
		fmt.Println("SYNC", c.Id, c.GetLinux().GetResources().GetMemory().GetLimit().GetValue())
	}
	fmt.Println("READY")
	return &api.SynchronizeResponse{}, nil
}

func (p *peer) CreateContainer(_ context.Context, r *api.CreateContainerRequest) (*api.CreateContainerResponse, error) {
	a := &api.ContainerAdjustment{}
	switch p.mode {
	case "error":
		return nil, fmt.Errorf("rejected")
	case "disconnect":
		os.Exit(0)
	case "memory":
		a.SetLinuxMemoryLimit(96 << 20)
	case "conflict":
		a.SetLinuxMemoryLimit(128 << 20)
	case "cpu":
		if r.Container.GetLinux().GetResources().GetMemory().GetLimit().GetValue() != 96<<20 {
			return nil, fmt.Errorf("missing prior adjustment")
		}
		a.SetLinuxCPUQuota(50000)
		a.SetLinuxCPUPeriod(100000)
	case "invalid":
		a.SetLinuxCPUPeriod(2)
	default:
		return nil, fmt.Errorf("bad mode")
	}
	return &api.CreateContainerResponse{Adjust: a}, nil
}

func (*peer) PostCreateContainer(_ context.Context, r *api.PostCreateContainerRequest) (*api.PostCreateContainerResponse, error) {
	fmt.Fprintln(os.Stderr, "CREATED", r.Container.Id, r.Container.GetLinux().GetResources().GetMemory().GetLimit().GetValue())
	return &api.PostCreateContainerResponse{}, nil
}

func (*peer) UpdateContainer(_ context.Context, r *api.UpdateContainerRequest) (*api.UpdateContainerResponse, error) {
	if r.GetLinuxResources().GetMemory().GetLimit().GetValue() != 113<<20 {
		return nil, fmt.Errorf("unexpected update")
	}
	u := &api.ContainerUpdate{ContainerId: r.Container.Id}
	u.SetLinuxMemoryLimit(112 << 20)
	return &api.UpdateContainerResponse{Update: []*api.ContainerUpdate{u}}, nil
}

func (*peer) PostUpdateContainer(_ context.Context, r *api.PostUpdateContainerRequest) (*api.PostUpdateContainerResponse, error) {
	fmt.Println("UPDATED", r.Container.Id, r.Container.GetLinux().GetResources().GetMemory().GetLimit().GetValue())
	return &api.PostUpdateContainerResponse{}, nil
}

func (*peer) StopContainer(_ context.Context, r *api.StopContainerRequest) (*api.StopContainerResponse, error) {
	fmt.Fprintln(os.Stderr, "STOPPED", r.Container.Id)
	return &api.StopContainerResponse{}, nil
}

func check(err error) {
	if err != nil {
		log.Fatal(err)
	}
}

func main() {
	conn, err := net.Dial("unix", os.Args[1])
	check(err)
	mux := multiplex.Multiplex(conn)
	l, err := mux.Listen(multiplex.PluginServiceConn)
	check(err)
	server, err := ttrpc.NewServer()
	check(err)
	api.RegisterPluginService(server, &peer{mode: os.Args[3]})
	ctx := context.Background()
	go func() { check(server.Serve(ctx, l)) }()
	sock, err := mux.Open(multiplex.RuntimeServiceConn)
	check(err)
	client := api.NewRuntimeClient(ttrpc.NewClient(sock))
	_, err = client.RegisterPlugin(ctx, &api.RegisterPluginRequest{PluginIdx: os.Args[2], PluginName: "resource-test"})
	check(err)
	scanner := bufio.NewScanner(os.Stdin)
	for scanner.Scan() {
		f := strings.Fields(scanner.Text())
		req := &api.UpdateContainersRequest{}
		if f[0] == "evict" {
			req.Evict = []*api.ContainerEviction{{ContainerId: f[1], Reason: "acceptance"}}
		} else {
			u := &api.ContainerUpdate{ContainerId: f[1]}
			u.SetLinuxMemoryLimit(128 << 20)
			if f[0] == "tiny" {
				u.SetLinuxMemoryLimit(4096)
				u.SetLinuxCPUQuota(75000)
			}
			if f[0] == "bad" {
				u.SetLinuxCPUPeriod(1)
			}
			req.Update = []*api.ContainerUpdate{u}
			if f[0] == "duplicate" {
				req.Update = append(req.Update, u)
			}
		}
		call, cancel := context.WithTimeout(ctx, 7*time.Second)
		reply, err := client.UpdateContainers(call, req)
		cancel()
		if err != nil {
			fmt.Println("ERROR", err)
		} else {
			fmt.Println("FAILED", len(reply.Failed))
		}
	}
}
